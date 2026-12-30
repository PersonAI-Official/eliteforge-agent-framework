mod chat_completions;
mod content;
mod embeddings;
mod registry;
mod responses;
mod usage;
pub use chat_completions::{ChatCompletionsAdapter, chat_completions_request};
pub use embeddings::{EmbeddingsAdapter, embeddings_request};
pub use registry::{ModelProtocolAdapter, adapter_for_protocol};
pub use responses::{
    ResponsesAdapter, responses_request, responses_steer_input_items,
    responses_websocket_create_event,
};
pub(crate) use responses::{
    is_steered_incomplete, parse_responses_response, parse_responses_stream_event,
    responses_event_type, responses_event_usage, responses_incomplete_reason,
    responses_response_id, shift_response_output_indices, shift_stream_event_output_index,
};
