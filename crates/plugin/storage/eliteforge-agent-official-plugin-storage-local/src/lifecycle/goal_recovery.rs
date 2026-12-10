use super::*;

/// Repair only the old, atomically recorded AwaitingInput -> Paused bug.
/// Never replay execution or override a later user decision/goal mutation.
pub(super) fn repair_waiting_goals(c: &mut rusqlite::Connection) -> Result<(), StateError> {
    let tx = begin(c).map_err(sql)?;
    let candidates = {
        let mut query = tx.prepare(
            "SELECT g.record, f.run_id FROM ef_goals g
             JOIN ef_events e ON e.goal_id=g.id AND e.session_id=g.session_id
             JOIN ef_events f ON f.session_id=e.session_id AND f.sequence=e.sequence+1
             WHERE g.status='PAUSED'
               AND json_extract(g.record,'$.reason')='execution_requires_attention'
               AND e.kind='GOAL_STATE_CHANGED'
               AND json_extract(e.record,'$.payload.status')='PAUSED'
               AND json_extract(e.record,'$.payload.reason')='execution_requires_attention'
               AND e.sequence=(SELECT max(sequence) FROM ef_events
                   WHERE goal_id=g.id AND kind GLOB 'GOAL_*')
               AND f.kind='RUN_FINISHED' AND f.goal_id=g.id
               AND json_extract(f.record,'$.payload.status')='AWAITING_INPUT'
               AND json_extract(f.record,'$.payload.error') IS NULL
               AND json_extract(e.record,'$.created_at_ms')=json_extract(f.record,'$.created_at_ms')
               AND NOT EXISTS (SELECT 1 FROM ef_runs r WHERE r.owner_session_id=g.session_id
                   AND r.status IN ('FAILED','CANCELLED','EXHAUSTED','RECOVERY_REQUIRED'))
               AND EXISTS (SELECT 1 FROM ef_sessions s WHERE s.id=g.session_id AND s.status='ACTIVE')"
        ).map_err(sql)?;
        query
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(sql)?
            .map(|row| {
                let (record, run) = row.map_err(sql)?;
                Ok((decode::<GoalRecord>(record)?, run))
            })
            .collect::<Result<Vec<_>, StateError>>()?
    };
    for (mut goal, run) in candidates {
        goal.status = GoalStatus::Active;
        goal.reason = None;
        goal.revision = goal.revision.checked_add(1).ok_or(StateError::Conflict)?;
        goal.updated_at_ms = lifecycle_time_ms();
        tx.execute(
            "UPDATE ef_goals SET status='ACTIVE',revision=?2,record=?3 WHERE id=?1",
            params![goal.id, goal.revision, encode(&goal)?],
        )
        .map_err(sql)?;
        let mut event = SessionEvent::new(
            &goal.session_id,
            "GOAL_STATE_CHANGED",
            json!({"status":"ACTIVE","reason":"legacy_waiting_input_repaired"}),
        );
        event.goal_id = Some(goal.id);
        event.run_id =
            Some(RunId::parse_str(&run).map_err(|e| StateError::Invalid(e.to_string()))?);
        append(&tx, event)?;
    }
    tx.commit().map_err(sql)
}
