use eliteforge_agent_core::{AutoRouteCandidate, Modality, ModelRef};
use std::collections::BTreeMap;

/// One host-authorized PersonAI instance, with platform-declared metadata.
pub struct PersonAiEmbeddingModel {
    pub model: ModelRef,
    pub dimension: Option<usize>,
    pub tags: Vec<String>,
}
#[derive(Clone, Copy)]
pub enum PersonAiEmbeddingKind {
    Text,
    Multimodal,
}

/// Conservative provider request profile. Multimodal deployments admit at most
/// four items per request; callers may impose a smaller local budget.
pub fn personai_embedding_batch_limit(kind: PersonAiEmbeddingKind) -> usize {
    match kind {
        PersonAiEmbeddingKind::Text => 32,
        PersonAiEmbeddingKind::Multimodal => 4,
    }
}

/// PersonAI-specific tag semantics belong here, never in Framework Core.
/// A logical model is eligible only when every available instance agrees with
/// the requested capability and index dimension; instance rotation then stays in one space.
pub fn personai_embedding_candidates(
    models: impl IntoIterator<Item = PersonAiEmbeddingModel>,
    kind: PersonAiEmbeddingKind,
    dimension: Option<usize>,
) -> Vec<AutoRouteCandidate> {
    let mut groups = BTreeMap::<ModelRef, Vec<PersonAiEmbeddingModel>>::new();
    for model in models {
        groups.entry(model.model.clone()).or_default().push(model);
    }
    groups
        .into_iter()
        .filter_map(|(model, instances)| {
            let compatible = instances.iter().all(|instance| {
                dimension.is_none_or(|required| instance.dimension == Some(required))
                    && match kind {
                        PersonAiEmbeddingKind::Multimodal => instance
                            .tags
                            .iter()
                            .any(|tag| tag == "multimodal_embedding"),
                        PersonAiEmbeddingKind::Text => {
                            instance.tags.iter().any(|tag| tag == "text_embedding")
                                && !instance
                                    .tags
                                    .iter()
                                    .any(|tag| tag == "multimodal_embedding")
                        }
                    }
            });
            if !compatible {
                return None;
            }
            let mut candidate = AutoRouteCandidate::new(model);
            candidate.protocol = "personai.embeddings".into();
            candidate.input_modalities = match kind {
                PersonAiEmbeddingKind::Text => vec![Modality::Text],
                PersonAiEmbeddingKind::Multimodal => vec![Modality::Text, Modality::Image],
            };
            candidate
                .metadata
                .insert(super::PERSONAI_PROVIDER.into(), true.into());
            Some(candidate)
        })
        .collect()
}

