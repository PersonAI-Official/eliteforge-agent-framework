//! Full-duplex adapter for PersonAI's encrypted audio transcription WebSocket.
use std::sync::Arc;

use async_trait::async_trait;
use crab_serverapi::audio::AudioTranscriptionsClient;
use eliteforge_agent_core::{
    Content, MediaSource, Modality, ModelError, RealtimeEvent, RealtimeInput, RealtimeModel,
    RealtimeRequest, RealtimeSession,
};

use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};

use tokio_util::sync::CancellationToken;

use crate::models::BoundPersonAiModels;

pub struct PersonAiRealtimeAdapter {
    pub binding: Arc<BoundPersonAiModels>,
    pub server_base_url: String,
}

pub struct PersonAiRealtimeSession {
    commands: mpsc::Sender<Value>,
    events: Mutex<mpsc::Receiver<RealtimeEvent>>,
    cancel: CancellationToken,
}

impl Drop for PersonAiRealtimeSession {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[async_trait]
impl RealtimeModel for PersonAiRealtimeAdapter {
    async fn connect(
        &self,
        model: &str,
        request: RealtimeRequest,
        cancellation: CancellationToken,
    ) -> Result<Arc<dyn RealtimeSession>, ModelError> {
        self.binding.ensure_current()?;
        if model != "speech-auto"
            || request.input != vec![Modality::Audio]
            || request.output != vec![Modality::Text]
        {
            return Err(ModelError::Fatal(
                "PersonAI realtime supports speech-auto Audio → Text only".into(),
            ));
        }
        let account = self.binding.authorization();
        account
            .validate_gateway_access()
            .map_err(|error| ModelError::Fatal(error.to_string()))?;
        let client = AudioTranscriptionsClient::new(&self.server_base_url)
            .map_err(|e| ModelError::Fatal(e.to_string()))?;
        let mut websocket = client
            .connect(&account)
            .await
            .map_err(|e| ModelError::Transient(e.to_string()))?;
        websocket
            .start_with_sample_rate("", None, None, true, None, 24000)
            .await
            .map_err(|e| ModelError::Transient(e.to_string()))?;
        let (mut writer, mut reader) = websocket.split();
        let (command_tx, mut command_rx) = mpsc::channel::<Value>(32);
        let (event_tx, event_rx) = mpsc::channel::<RealtimeEvent>(64);
        let close = cancellation.child_token();
        let worker_cancel = close.clone();
        tokio::spawn(async move {
            // 外层取消可中断任何发送或事件背压，不能只在空闲的 select 中检查。
            let exchange = async {
                loop {
                    tokio::select! {
                        command = command_rx.recv() => match command {
                            Some(command) => writer.send_encrypted(&command).await?,
                            None => break,
                        },
                        incoming = reader.receive() => {
                            let value = incoming?;
                            if value["type"] == "stopped" || value["type"] == "session.finished" {
                                break;
                            }
                            if let Some(event) = map_event(&value) {
                                let failed = matches!(event, RealtimeEvent::Error(_));
                                if event_tx.send(event).await.is_err() || failed { break; }
                            }
                        }
                    }
                }
                Ok::<_, crab_serverapi::error::ServerApiError>(())
            };
            tokio::select! {
                biased;
                _ = worker_cancel.cancelled() => {},
                result = exchange => if let Err(error) = result {
                    let _ = event_tx.try_send(RealtimeEvent::Error(error.to_string()));
                }
            }
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), writer.close()).await;
            let _ = event_tx.try_send(RealtimeEvent::Completed);
        });
        Ok(Arc::new(PersonAiRealtimeSession {
            commands: command_tx,
            events: Mutex::new(event_rx),
            cancel: close,
        }))
    }
}

#[async_trait]
impl RealtimeSession for PersonAiRealtimeSession {
    async fn send(&self, input: RealtimeInput) -> Result<(), ModelError> {
        let payload = match input {
            RealtimeInput::Commit => json!({"type": "commit"}),
            RealtimeInput::Interrupt => json!({"type": "stop"}),
            RealtimeInput::Content(content) => audio_command(content)?,
        };
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(ModelError::Transient("PersonAI realtime session closed".into())),
            result = self.commands.send(payload) => result.map_err(|_| ModelError::Transient("PersonAI realtime session closed".into())),
        }
    }

    async fn next(&self) -> Result<Option<RealtimeEvent>, ModelError> {
        Ok(self.events.lock().await.recv().await)
    }

    async fn close(&self) -> Result<(), ModelError> {
        self.cancel.cancel();
        Ok(())
    }
}

fn audio_command(content: Content) -> Result<Value, ModelError> {
    let [eliteforge_agent_core::ContentBlock::Media { media }] = content.0.as_slice() else {
        return Err(ModelError::Fatal(
            "PersonAI realtime accepts one inline audio block".into(),
        ));
    };
    if !media.mime_type.starts_with("audio/") {
        return Err(ModelError::Fatal(
            "PersonAI realtime requires audio input".into(),
        ));
    }
    let MediaSource::Base64(encoded) = &media.source else {
        return Err(ModelError::Fatal(
            "PersonAI realtime requires inline base64 audio".into(),
        ));
    };
    Ok(json!({"type": "audio", "audio": encoded}))
}

fn map_event(message: &Value) -> Option<RealtimeEvent> {
    if message["type"] == "error" {
        return Some(RealtimeEvent::Error(
            message["message"]
                .as_str()
                .unwrap_or("PersonAI realtime error")
                .into(),
        ));
    }
    let payload = if message["type"] == "realtime_event" {
        &message["event"]
    } else {
        message
    };
    let text = payload["text"]
        .as_str()
        .or_else(|| payload["transcript"].as_str())
        .or_else(|| payload["delta"].as_str());
    text.map(|value| RealtimeEvent::Transcript(value.into()))
}

