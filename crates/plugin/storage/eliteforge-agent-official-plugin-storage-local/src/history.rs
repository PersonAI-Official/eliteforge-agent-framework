//! Public history over the unified `ef_runs` row and the normalized record
//! tables. History reads only the requested session; turn deletion flips
//! `in_model_context` on the deleted runs' messages and invalidates derived
//! projections in the same transaction.
use crate::{
    SqliteStateStore,
    database::begin,
    lifecycle::{insert_session, require_session},
    runs::*,
    state::{bump_versions, ensure_branch, records},
};
use async_trait::async_trait;
use eliteforge_agent_core::*;
use rusqlite::Connection;
use std::collections::{BTreeMap, HashMap, HashSet};

fn history_run(row: &RunRow) -> Result<HistoryRun, StateError> {
    row.history()
}
fn in_list(column: &str, count: usize) -> String {
    format!("{column} IN ({})", crate::schema::placeholders(count))
}
/// Records of one run, grouped in first-appearance order.
fn group(groups: &mut Vec<(RunId, crate::RunRecords)>, run: RunId) -> &mut crate::RunRecords {
    if let Some(index) = groups.iter().position(|(id, _)| *id == run) {
        &mut groups[index].1
    } else {
        groups.push((run, crate::RunRecords::default()));
        &mut groups.last_mut().expect("non-empty").1
    }
}
fn history_status(status: HistoryStatus) -> &'static str {
    match status {
        HistoryStatus::Running | HistoryStatus::Planned | HistoryStatus::Approved => RUNNING,
        HistoryStatus::Waiting => WAITING,
        HistoryStatus::Completed => COMPLETED,
        HistoryStatus::Interrupted => CANCELLED,
        HistoryStatus::Failed => FAILED,
        HistoryStatus::Unknown => RECOVERY_REQUIRED,
    }
}
fn history_version(connection: &Connection, session: &str) -> Result<String, StateError> {
    Ok(crate::lifecycle::session_row(connection, session)
        .map(|row| row.history_version)
        .unwrap_or_else(|_| "0".into()))
}

#[async_trait]
impl HistoryStore for SqliteStateStore {
    async fn deleted_runs(&self, session: &str) -> Result<Vec<RunId>, StateError> {
        let session = session.to_owned();
        self.execute_read(move |c| {
            let mut query = c
                .prepare("SELECT id FROM ef_runs WHERE session_id=?1 AND deleted_at_ms IS NOT NULL ORDER BY ordinal")
                .map_err(crate::schema::sql)?;
            let rows = query.query_map([session], |r| r.get::<_, String>(0)).map_err(crate::schema::sql)?;
            rows.map(|raw| RunId::parse_str(&raw.map_err(crate::schema::sql)?).map_err(|_| corrupt("stored run ID")))
                .collect()
        })
        .await
    }

    async fn delete_turn(
        &self,
        session: &str,
        root: RunId,
        expected: &str,
    ) -> Result<String, StateError> {
        let (session, root, expected) = (session.to_owned(), root.to_string(), expected.to_owned());
        self.execute(move |c| {
            let tx = begin(c).map_err(crate::schema::sql)?;
            require_session(&tx, &session, true)?;
            let version = history_version(&tx, &session)?;
            let already: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ef_runs WHERE session_id=?1 AND root_run_id=?2 AND deleted_at_ms IS NOT NULL)",
                    rusqlite::params![session, root],
                    |r| r.get(0),
                )
                .map_err(crate::schema::sql)?;
            // A retry after an ambiguous failure is harmless.
            if already {
                return Ok(version);
            }
            if version != expected {
                return Err(StateError::Conflict);
            }
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ef_runs WHERE session_id=?1 AND root_run_id=?2)",
                    rusqlite::params![session, root],
                    |r| r.get(0),
                )
                .map_err(crate::schema::sql)?;
            if !exists {
                return Err(StateError::NotFound);
            }
            let now = unix_time_ms();
            // Pending input, sibling/child activity and live leases prevent a rebase.
            let active: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ef_runs WHERE (session_id=?1 OR owner_session_id=?1) AND status IN ('RUNNING','WAITING'))",
                    [&session],
                    |r| r.get(0),
                )
                .map_err(crate::schema::sql)?;
            if active || busy(&tx, &session, Some(&session), now)? {
                return Err(StateError::Busy);
            }
            tx.execute(
                "UPDATE ef_runs SET deleted_at_ms=?3 WHERE session_id=?1 AND root_run_id=?2",
                rusqlite::params![session, root, signed(now)?],
            )
            .map_err(crate::schema::sql)?;
            // Every message of the turn leaves future model context; audit rows stay.
            tx.execute(
                "UPDATE ef_messages SET in_model_context=0 WHERE session_id=?1 AND run_id IN (SELECT id FROM ef_runs WHERE session_id=?1 AND root_run_id=?2 AND deleted_at_ms IS NOT NULL)",
                rusqlite::params![session, root],
            )
            .map_err(crate::schema::sql)?;
            for sql in [
                "DELETE FROM ef_run_checkpoints WHERE run_id IN (SELECT id FROM ef_runs WHERE session_id=?1 AND status IN ('RUNNING','WAITING'))",
                "UPDATE ef_interactions SET status='CLOSED' WHERE session_id=?1 AND status='PENDING' AND answered_at_ms IS NULL AND run_id IN (SELECT id FROM ef_runs WHERE session_id=?1 AND status IN ('RUNNING','WAITING'))",
                "DELETE FROM ef_context_summaries WHERE session_id=?1",
            ] {
                tx.execute(sql, [&session]).map_err(crate::schema::sql)?;
            }
            let revision = RunId::new_v4().to_string();
            let changed = tx
                .execute(
                    "UPDATE ef_sessions SET history_version=?2,context_revision=context_revision+1 WHERE id=?1",
                    rusqlite::params![session, revision],
                )
                .map_err(crate::schema::sql)?;
            if changed != 1 {
                return Err(StateError::NotFound);
            }
            // Summary keys and snapshot caches are scoped to a branch
            // generation; editing the transcript gives every branch a new one.
            tx.execute(
                "UPDATE ef_branches SET generation=?2,lease_owner=NULL,lease_until_ms=0 WHERE session_id=?1",
                rusqlite::params![session, RunId::new_v4().to_string()],
            )
            .map_err(crate::schema::sql)?;
            tx.commit().map_err(crate::schema::sql)?;
            Ok(revision)
        })
        .await
    }

    /// The edit marker `delete_turn` compares: the session's history version.
    async fn context_revision(&self, session: &str) -> Result<String, StateError> {
        let session = session.to_owned();
        self.execute_read(move |c| history_version(c, &session))
            .await
    }

    async fn context_revisions(&self, session_ids: &[String]) -> Result<Vec<String>, StateError> {
        let unique: Vec<String> = session_ids
            .iter()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let found: HashMap<String, String> = if unique.is_empty() {
            HashMap::new()
        } else {
            self.execute_read(move |c| {
                let mut query = c
                    .prepare(&format!(
                        "SELECT id,history_version FROM ef_sessions WHERE deleted_at_ms IS NULL AND {}",
                        in_list("id", unique.len())
                    ))
                    .map_err(crate::schema::sql)?;
                let rows = query
                    .query_map(rusqlite::params_from_iter(unique.iter().cloned()), |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .map_err(crate::schema::sql)?
                    .collect::<Result<HashMap<_, _>, _>>()
                    .map_err(crate::schema::sql)?;
                Ok(rows)
            })
            .await?
        };
        Ok(session_ids
            .iter()
            .map(|id| found.get(id).cloned().unwrap_or_else(|| "0".into()))
            .collect())
    }

    async fn latest_step_models(
        &self,
        run_ids: &[RunId],
    ) -> Result<Vec<Option<ModelRef>>, StateError> {
        let unique: Vec<String> = run_ids
            .iter()
            .map(ToString::to_string)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let found: HashMap<String, Option<ModelRef>> = if unique.is_empty() {
            HashMap::new()
        } else {
            self.execute_read(move |c| {
                let mut query = c
                    .prepare(&format!(
                        "SELECT run_id,model_json FROM (SELECT s.run_id,s.model_json,ROW_NUMBER() OVER (PARTITION BY s.run_id ORDER BY s.sequence DESC,s.attempt DESC) AS rank FROM ef_run_steps s JOIN ef_runs r ON r.id=s.run_id WHERE {} AND s.model_json IS NOT NULL AND r.deleted_at_ms IS NULL) WHERE rank=1",
                        in_list("r.id", unique.len())
                    ))
                    .map_err(crate::schema::sql)?;
                let rows = query
                    .query_map(rusqlite::params_from_iter(unique.iter().cloned()), |row| {
                        Ok((row.get(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(crate::schema::sql)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(crate::schema::sql)?;
                rows.into_iter()
                    .map(|(run, json)| Ok((run, Some(decode(json)?))))
                    .collect()
            })
            .await?
        };
        Ok(run_ids
            .iter()
            .map(|id| found.get(&id.to_string()).cloned().flatten())
            .collect())
    }

    async fn usage_summaries(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<Option<UsageSummary>>, StateError> {
        let unique: Vec<String> = session_ids
            .iter()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let mut summaries: HashMap<String, UsageSummary> = if unique.is_empty() {
            HashMap::new()
        } else {
            self.execute_read(move |c| {
                let list = in_list("r.session_id", unique.len());
                let mut totals: HashMap<String, UsageSummary> = HashMap::new();
                {
                    let mut query = c
                        .prepare(&format!(
                            "SELECT r.session_id,SUM(s.input_tokens),SUM(s.output_tokens),SUM(s.cached_input_tokens),SUM(s.reasoning_tokens),COUNT(*) FROM ef_run_steps s JOIN ef_runs r ON r.id=s.run_id WHERE {list} AND r.deleted_at_ms IS NULL AND s.input_tokens IS NOT NULL GROUP BY r.session_id"
                        ))
                        .map_err(crate::schema::sql)?;
                    let rows = query
                        .query_map(rusqlite::params_from_iter(unique.iter().cloned()), |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Option<i64>>(1)?,
                                row.get::<_, Option<i64>>(2)?,
                                row.get::<_, Option<i64>>(3)?,
                                row.get::<_, Option<i64>>(4)?,
                                row.get::<_, i64>(5)?,
                            ))
                        })
                        .map_err(crate::schema::sql)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(crate::schema::sql)?;
                    for (session, input, output, cached, reasoning, steps) in rows {
                        totals.insert(
                            session,
                            UsageSummary {
                                input_tokens: input.unwrap_or(0).max(0) as u64,
                                output_tokens: output.unwrap_or(0).max(0) as u64,
                                cached_input_tokens: cached.unwrap_or(0).max(0) as u64,
                                reasoning_tokens: reasoning.unwrap_or(0).max(0) as u64,
                                steps: steps.max(0) as u32,
                                latest: None,
                            },
                        );
                    }
                }
                {
                    let mut query = c
                        .prepare(&format!(
                            "SELECT session_id,step_id,run_id,model_json,input_tokens,output_tokens,cached_input_tokens,reasoning_tokens,finished_at_ms FROM (SELECT r.session_id,s.id AS step_id,s.run_id,s.model_json,s.input_tokens,s.output_tokens,s.cached_input_tokens,s.reasoning_tokens,s.finished_at_ms,ROW_NUMBER() OVER (PARTITION BY r.session_id ORDER BY s.finished_at_ms DESC,s.sequence DESC,s.attempt DESC) AS rank FROM ef_run_steps s JOIN ef_runs r ON r.id=s.run_id WHERE {list} AND r.deleted_at_ms IS NULL AND s.input_tokens IS NOT NULL AND s.finished_at_ms IS NOT NULL) WHERE rank=1"
                        ))
                        .map_err(crate::schema::sql)?;
                    let rows = query
                        .query_map(rusqlite::params_from_iter(unique.iter().cloned()), |row| {
                            let model: Option<String> = row.get(3)?;
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                model,
                                row.get::<_, i64>(4)?,
                                row.get::<_, i64>(5)?,
                                row.get::<_, Option<i64>>(6)?,
                                row.get::<_, Option<i64>>(7)?,
                                row.get::<_, Option<i64>>(8)?,
                            ))
                        })
                        .map_err(crate::schema::sql)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(crate::schema::sql)?;
                    for (session, step_id, run_id, model, input, output, cached, reasoning, finished) in rows {
                        let Some(summary) = totals.get_mut(&session) else {
                            continue;
                        };
                        summary.latest = Some(StepUsage {
                            step_id,
                            run_id: RunId::parse_str(&run_id).map_err(|_| corrupt("stored run ID"))?,
                            model: match model {
                                Some(json) => Some(decode(json)?),
                                None => None,
                            },
                            input_tokens: input.max(0) as u64,
                            output_tokens: output.max(0) as u64,
                            cached_input_tokens: cached.filter(|v| *v >= 0).map(|v| v as u64),
                            reasoning_tokens: reasoning.filter(|v| *v >= 0).map(|v| v as u64),
                            finished_at_ms: finished.filter(|v| *v >= 0).map(|v| v as u64),
                        });
                    }
                }
                Ok(totals)
            })
            .await?
        };
        Ok(session_ids.iter().map(|id| summaries.remove(id)).collect())
    }

    async fn validate_annotation_sources(
        &self,
        session: &str,
        annotations: &[MessageAnnotation],
    ) -> Result<(), StateError> {
        validate_annotations(annotations).map_err(StateError::Invalid)?;
        let ids: HashSet<String> = annotations.iter().map(|a| a.message_id.clone()).collect();
        let session = session.to_owned();
        self.execute_read(move |c| {
            if records::annotation_sources_valid(c, &session, &ids)? {
                Ok(())
            } else {
                Err(StateError::Invalid(
                    "annotation source is not in this session history".into(),
                ))
            }
        })
        .await
    }

    async fn run(&self, run_id: RunId) -> Result<HistoryRun, StateError> {
        self.execute_read(move |c| history_run(&load_run(c, run_id)?))
            .await
    }

    async fn runs(&self, run_ids: &[RunId]) -> Result<Vec<HistoryRun>, StateError> {
        if run_ids.is_empty() {
            return Ok(Vec::new());
        }
        let unique: Vec<String> = run_ids
            .iter()
            .map(ToString::to_string)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let found: HashMap<String, HistoryRun> = self
            .execute_read(move |c| {
                let mut query = c
                    .prepare(&format!(
                        "SELECT {RUN_COLUMNS} FROM ef_runs WHERE {}",
                        in_list("id", unique.len())
                    ))
                    .map_err(crate::schema::sql)?;
                let rows = query
                    .query_map(rusqlite::params_from_iter(unique.iter().cloned()), |row| {
                        Ok((row.get::<_, String>(1)?, RunRow::from_row(row)?))
                    })
                    .map_err(crate::schema::sql)?;
                let runs = rows
                    .map(|row| row.map_err(crate::schema::sql))
                    .collect::<Result<HashMap<_, _>, _>>()?;
                runs.into_iter()
                    .map(|(id, row)| Ok((id, history_run(&row)?)))
                    .collect()
            })
            .await?;
        run_ids
            .iter()
            .map(|id| {
                found
                    .get(&id.to_string())
                    .cloned()
                    .ok_or(StateError::NotFound)
            })
            .collect()
    }

    async fn read_session(
        &self,
        session_id: &str,
        query: HistoryQuery,
    ) -> Result<SessionHistory, StateError> {
        if session_id.trim().is_empty()
            || !(1..=100).contains(&query.limit)
            || query
                .cursor
                .as_ref()
                .is_some_and(|c| c.before > i64::MAX as u64)
        {
            return Err(StateError::Invalid(
                "history requires a session and limit 1..100".into(),
            ));
        }
        let session_id = session_id.to_owned();
        self.execute_read(move |c| {
            // A deferred read transaction fixes one WAL snapshot across the
            // version, run, record and pending-interaction reads.
            let tx = if c.is_autocommit() {
                crate::database::RequiredTransaction::Owned(
                    c.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
                        .map_err(crate::schema::sql)?,
                )
            } else {
                crate::database::RequiredTransaction::Joined(c)
            };
            require_session(&tx, &session_id, false)?;
            let version = crate::lifecycle::session_row(&tx, &session_id)?.history_version;
            if let Some(cursor) = &query.cursor
                && (cursor.session_id != session_id || cursor.version != version)
            {
                return Err(StateError::Conflict);
            }
            let before = query.cursor.as_ref().map_or(i64::MAX as u64, |c| c.before);
            let mut roots: Vec<(i64, String)> = {
                let mut statement = tx
                    .prepare(
                        "SELECT MIN(r.ordinal),r.root_run_id FROM ef_runs r WHERE r.session_id=?1 AND r.ordinal<?2 AND r.deleted_at_ms IS NULL GROUP BY r.root_run_id ORDER BY MIN(r.ordinal) DESC LIMIT ?3",
                    )
                    .map_err(crate::schema::sql)?;
                let rows = statement
                    .query_map(
                        rusqlite::params![session_id, signed(before)?, query.limit as i64 + 1],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(crate::schema::sql)?;
                rows.map(|row| row.map_err(crate::schema::sql)).collect::<Result<_, _>>()?
            };
            let more = roots.len() > query.limit;
            roots.truncate(query.limit);
            let next_cursor = more.then(|| roots.last().map(|(ordinal, _)| HistoryCursor {
                session_id: session_id.clone(),
                version: version.clone(),
                before: *ordinal as u64,
            })).flatten();
            roots.reverse();
            // Page roots bound every collection query; never load a whole session.
            let root_ids: Vec<String> = roots.iter().map(|(_, root)| root.clone()).collect();
            let mut order: HashMap<RunId, (usize, i64)> = HashMap::new();
            let mut runs: Vec<HistoryRun> = Vec::new();
            if !root_ids.is_empty() {
                let mut statement = tx
                    .prepare(&format!(
                        "SELECT {RUN_COLUMNS} FROM ef_runs r WHERE r.session_id=?1 AND r.deleted_at_ms IS NULL AND r.root_run_id IN ({}) ORDER BY r.ordinal",
                        crate::schema::placeholders(root_ids.len())
                    ))
                    .map_err(crate::schema::sql)?;
                let rows = statement
                    .query_map(rusqlite::params_from_iter(std::iter::once(session_id.clone()).chain(root_ids.iter().cloned())), RunRow::from_row)
                    .map_err(crate::schema::sql)?;
                let root_position: HashMap<&str, usize> = roots.iter().enumerate().map(|(i, (_, root))| (root.as_str(), i)).collect();
                for row in rows {
                    let row = row.map_err(crate::schema::sql)?;
                    let id = row.parse_id()?;
                    order.insert(id, (root_position.get(row.root_run_id.as_str()).copied().unwrap_or(0), row.ordinal));
                    runs.push(history_run(&row)?);
                }
            }
            let run_ids: Vec<String> = runs.iter().map(|run| run.id.to_string()).collect();
            let mut records = records::session_records(&tx, &session_id, &run_ids)?;
            // Group records by page turn, then by run order inside the turn.
            let key = |run: RunId| order.get(&run).copied().unwrap_or((0, 0));
            records.steps.sort_by_key(|step| key(step.run_id));
            records.messages.sort_by_key(|message| key(message.run_id));
            records.tool_invocations.sort_by_key(|tool| key(tool.run_id));
            records.interactions.sort_by_key(|interaction| key(interaction.run_id));
            let pending_interactions = records::pending_interactions(&tx, &session_id)?;
            let active_runs = {
                let mut statement = tx
                    .prepare(&format!("SELECT {RUN_COLUMNS} FROM ef_runs WHERE session_id=?1 AND status IN ('RUNNING','WAITING') AND deleted_at_ms IS NULL ORDER BY ordinal"))
                    .map_err(crate::schema::sql)?;
                let rows = statement.query_map([&session_id], RunRow::from_row).map_err(crate::schema::sql)?;
                rows.map(|row| history_run(&row.map_err(crate::schema::sql)?)).collect::<Result<Vec<_>, _>>()?
            };
            tx.commit().map_err(crate::schema::sql)?;
            Ok(SessionHistory {
                can_delete_turns: true,
                session_id,
                version,
                next_cursor,
                runs,
                records,
                pending_interactions,
                active_runs,
            })
        })
        .await
    }

    async fn run_records(&self, run_id: RunId) -> Result<crate::RunRecords, StateError> {
        self.execute_read(move |c| {
            load_run(c, run_id)?;
            records::run_records(c, run_id)
        })
        .await
    }

    async fn latest_non_summary_runs(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<Option<HistoryRun>>, StateError> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let unique: Vec<String> = session_ids
            .iter()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let found: HashMap<String, HistoryRun> = self
            .execute_read(move |c| {
                // Child runs never replace the owning chat's run; deleted turns
                // are not the session's latest. One row per session from SQL.
                let columns = RUN_COLUMNS.split(',').map(|column| format!("r.{column}")).collect::<Vec<_>>().join(",");
                let mut query = c
                    .prepare(&format!(
                        "SELECT {columns} FROM (SELECT r.*,ROW_NUMBER() OVER (PARTITION BY r.session_id ORDER BY r.started_at_ms DESC,r.ordinal DESC) AS rank FROM ef_runs r WHERE {} AND r.kind<>'SUMMARY' AND r.parent_run_id IS NULL AND r.deleted_at_ms IS NULL) r WHERE r.rank=1",
                        in_list("r.session_id", unique.len())
                    ))
                    .map_err(crate::schema::sql)?;
                let rows = query
                    .query_map(rusqlite::params_from_iter(unique.iter().cloned()), RunRow::from_row)
                    .map_err(crate::schema::sql)?;
                let mut latest: HashMap<String, HistoryRun> = HashMap::new();
                for row in rows {
                    let row = row.map_err(crate::schema::sql)?;
                    let session = row.session_id.clone();
                    let run = history_run(&row)?;
                    latest.entry(session).or_insert(run);
                }
                Ok(latest)
            })
            .await?;
        Ok(session_ids
            .iter()
            .map(|id| found.get(id).cloned())
            .collect())
    }

    async fn pending_interaction_counts(
        &self,
        session_ids: &[String],
    ) -> Result<BTreeMap<String, u32>, StateError> {
        if session_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let unique: Vec<String> = session_ids
            .iter()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        self.execute_read(move |c| {
            let mut query = c
                .prepare(&format!(
                    "SELECT i.session_id,COUNT(*) FROM ef_interactions i JOIN ef_runs r ON r.id=i.run_id AND r.deleted_at_ms IS NULL WHERE i.status=?1 AND i.answered_at_ms IS NULL AND r.status IN ('RUNNING','WAITING') AND i.session_id IN ({}) GROUP BY i.session_id",
                    (2..=unique.len() + 1).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",")
                ))
                .map_err(crate::schema::sql)?;
            let rows = query
                .query_map(rusqlite::params_from_iter(std::iter::once(records::PENDING.to_owned()).chain(unique.iter().cloned())), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(crate::schema::sql)?;
            rows.map(|row| {
                row.map_err(crate::schema::sql).and_then(|(session, count)| Ok((session, u32::try_from(count.max(0)).map_err(|_| corrupt("interaction count"))?)))
                })
                .collect()
        })
        .await
    }

    async fn import_history(
        &self,
        record: SessionRecord,
        runs: Vec<HistoryRun>,
        records: crate::RunRecords,
    ) -> Result<(), StateError> {
        self.execute(move |c| {
            let tx = begin(c).map_err(crate::schema::sql)?;
            let now = unix_time_ms();
            let session = &record;
            if matches!(crate::lifecycle::session(&tx, &session.id), Err(StateError::NotFound)) {
                if session.id.trim().is_empty()
                    || session.revision != 0
                    || session.status != SessionStatus::Active
                {
                    return Err(StateError::Invalid(
                        "new sessions must be active at revision zero with a nonempty identity".into(),
                    ));
                }
                insert_session(&tx, session)?;
            }
            let active: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ef_runs WHERE session_id=?1 AND status IN ('RUNNING','WAITING'))",
                    [&session.id],
                    |r| r.get(0),
                )
                .map_err(crate::schema::sql)?;
            if active || busy(&tx, &session.id, None, now)? {
                return Err(StateError::Busy);
            }
            for run in &runs {
                if let Some(existing) = load_run(&tx, run.id).optional()?
                    && existing.session_id != session.id
                {
                    return Err(StateError::Conflict);
                }
                tx.execute(
                    "INSERT INTO ef_runs(id,ordinal,session_id,owner_session_id,root_run_id,parent_run_id,goal_id,scope,branch,kind,status,lease_owner,lease_generation,lease_until_ms,error,result_json,host_metadata_json,started_at_ms,finished_at_ms,deleted_at_ms)
                     VALUES (?1,?8,?2,?2,?3,NULL,NULL,'main','main','IMPORT',?4,NULL,0,0,?5,NULL,NULL,?6,?7,NULL)
                     ON CONFLICT(id) DO UPDATE SET root_run_id=excluded.root_run_id,status=excluded.status,error=excluded.error,started_at_ms=excluded.started_at_ms,finished_at_ms=excluded.finished_at_ms",
                    rusqlite::params![
                        run.id.to_string(),
                        session.id,
                        run.root_run_id.to_string(),
                        history_status(run.status),
                        run.error,
                        signed(run.started_at_ms)?,
                        optional_signed(run.finished_at_ms)?,
                        next_run_ordinal(&tx, &session.id)?
                    ],
                )
                .map_err(crate::schema::sql)?;
            }
            ensure_branch(&tx, &session.id, "main", now)?;
            // Records apply per run, in commit order; each message keeps its own
            // `in_model_context` flag (hidden failed attempts stay hidden).
            let mut groups: Vec<(RunId, crate::RunRecords)> = Vec::new();
            for step in records.steps { group(&mut groups, step.run_id).steps.push(step); }
            for message in records.messages { group(&mut groups, message.history.run_id).messages.push(message); }
            for call in records.tool_calls { group(&mut groups, call.record.run_id).tool_calls.push(call); }
            for interaction in records.interactions { group(&mut groups, interaction.run_id).interactions.push(interaction); }
            let mut touched = records::Touched::default();
            for (run, group) in groups {
                let written = records::apply(&tx, &session.id, run, "main", &group, now)?;
                touched.messages |= written.messages;
                touched.any |= written.any;
            }
            if touched.any {
                bump_versions(&tx, &session.id, touched.messages)?;
            }
            tx.commit().map_err(crate::schema::sql)
        })
        .await
    }
}
