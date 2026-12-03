use std::{future::Future, sync::Arc, time::Duration};

use opus::{Application, Channels, Encoder};
use tokio::sync::{mpsc, oneshot, Notify};
use webrtc::{
    api::{
        media_engine::{MediaEngine, MIME_TYPE_OPUS},
        APIBuilder,
    },
    data_channel::RTCDataChannel,
    media::Sample,
    peer_connection::{
        configuration::RTCConfiguration, peer_connection_state::RTCPeerConnectionState,
        sdp::session_description::RTCSessionDescription, RTCPeerConnection,
    },
    rtp_transceiver::{
        rtp_codec::RTCRtpCodecCapability, rtp_transceiver_direction::RTCRtpTransceiverDirection,
        RTCRtpTransceiverInit,
    },
    track::track_local::track_local_static_sample::TrackLocalStaticSample,
};

use crate::{
    openai_realtime::{
        parse_transcription_event, OpenAiRealtimeTranscriptionError as Error,
        OpenAiRealtimeTranscriptionEvent as Event,
    },
    protocol::TranscriptionAnswer,
};

pub(crate) struct WebRtcTranscription {
    peer: Arc<RTCPeerConnection>,
    track: Arc<TrackLocalStaticSample>,
    data: Arc<RTCDataChannel>,
    events: mpsc::Receiver<Result<Event, Error>>,
    disconnected: Arc<Notify>,
    encoder: Encoder,
    expires: Option<tokio::time::Instant>,
}

impl WebRtcTranscription {
    pub(crate) async fn connect(
        exchange: impl AsyncFnOnce(String) -> Result<TranscriptionAnswer, String>,
        cancelled: impl Future<Output = ()>,
        timeout: Duration,
    ) -> Result<Option<Self>, String> {
        let peer = Self::new_peer().await?;
        Self::connect_peer(peer, exchange, cancelled, timeout).await
    }

    async fn new_peer() -> Result<Arc<RTCPeerConnection>, String> {
        install_crypto_provider();
        let mut media = MediaEngine::default();
        media
            .register_default_codecs()
            .map_err(|error| error.to_string())?;
        let api = APIBuilder::new().with_media_engine(media).build();
        let peer = api
            .new_peer_connection(RTCConfiguration::default())
            .await
            .map_err(|error| error.to_string())?;
        Ok(Arc::new(peer))
    }

    async fn connect_peer(
        peer: Arc<RTCPeerConnection>,
        exchange: impl AsyncFnOnce(String) -> Result<TranscriptionAnswer, String>,
        cancelled: impl Future<Output = ()>,
        timeout: Duration,
    ) -> Result<Option<Self>, String> {
        let result = tokio::select! {
            result = tokio::time::timeout(timeout, Self::negotiate(peer.clone(), exchange)) => {
                match result {
                    Ok(result) => result.map(Some),
                    Err(_) => Err("WebRTC transcription connection timed out".into()),
                }
            }
            () = cancelled => Ok(None),
        };
        if !matches!(result, Ok(Some(_))) {
            let _ = tokio::time::timeout(Duration::from_secs(1), peer.close()).await;
        }
        result
    }

    async fn negotiate(
        peer: Arc<RTCPeerConnection>,
        exchange: impl AsyncFnOnce(String) -> Result<TranscriptionAnswer, String>,
    ) -> Result<Self, String> {
        let track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                rtcp_feedback: vec![],
            },
            "microphone".to_owned(),
            "transcription".to_owned(),
        ));
        peer.add_transceiver_from_track(
            track.clone(),
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Sendonly,
                send_encodings: vec![],
            }),
        )
        .await
        .map_err(|error| error.to_string())?;
        let data = peer
            .create_data_channel("oai-events", None)
            .await
            .map_err(|error| error.to_string())?;
        let (event_tx, events) = mpsc::channel(128);
        let disconnected = Arc::new(Notify::new());
        let (ready_tx, ready_rx) = oneshot::channel();
        data.on_open(Box::new(move || {
            Box::pin(async move {
                let _ = ready_tx.send(());
            })
        }));
        let closed = disconnected.clone();
        data.on_close(Box::new(move || {
            let closed = closed.clone();
            Box::pin(async move {
                closed.notify_one();
            })
        }));
        let closed = disconnected.clone();
        peer.on_peer_connection_state_change(Box::new(move |state| {
            let closed = closed.clone();
            Box::pin(async move {
                if matches!(
                    state,
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                ) {
                    closed.notify_one();
                }
            })
        }));
        let overflow = disconnected.clone();
        data.on_message(Box::new(move |message| {
            let event_tx = event_tx.clone();
            let disconnected = overflow.clone();
            Box::pin(async move {
                let Ok(value) = serde_json::from_slice(&message.data) else {
                    return;
                };
                if let Some(event) = parse_transcription_event(&value) {
                    if event_tx.try_send(event).is_err() {
                        disconnected.notify_one();
                    }
                }
            })
        }));
        let mut gathering = peer.gathering_complete_promise().await;
        let offer = peer
            .create_offer(None)
            .await
            .map_err(|error| error.to_string())?;
        peer.set_local_description(offer)
            .await
            .map_err(|error| error.to_string())?;
        gathering.recv().await;
        let offer = peer
            .local_description()
            .await
            .ok_or("WebRTC offer is missing")?;
        let answer = exchange(offer.sdp).await?;
        let expires = answer
            .max_seconds
            .map(|seconds| tokio::time::Instant::now() + Duration::from_secs(seconds.into()));
        let description =
            RTCSessionDescription::answer(answer.sdp).map_err(|error| error.to_string())?;
        peer.set_remote_description(description)
            .await
            .map_err(|error| error.to_string())?;
        tokio::select! {
            ready = ready_rx => ready.map_err(|_| "WebRTC transcription channel failed to open")?,
            () = disconnected.notified() => return Err("WebRTC transcription disconnected during setup".into()),
        }

        Ok(Self {
            peer,
            track,
            data,
            events,
            disconnected,
            encoder: Encoder::new(24_000, Channels::Mono, Application::Voip)
                .map_err(|error| error.to_string())?,
            expires,
        })
    }

    pub(crate) async fn append(&mut self, pcm: &[u8]) -> Result<(), String> {
        let samples: Vec<i16> = pcm
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let mut packet = vec![0; 1275];
        let written = self
            .encoder
            .encode(&samples, &mut packet)
            .map_err(|error| error.to_string())?;
        packet.truncate(written);
        self.track
            .write_sample(&Sample {
                data: packet.into(),
                duration: Duration::from_secs_f64(samples.len() as f64 / 24_000.0),
                ..Default::default()
            })
            .await
            .map_err(|error| error.to_string())
    }

    pub(crate) async fn command(&self, command: &'static str) -> Result<(), String> {
        self.data
            .send_text(serde_json::json!({ "type": command }).to_string())
            .await
            .map(drop)
            .map_err(|error| error.to_string())
    }

    pub(crate) async fn clear(
        &mut self,
        mut discard_item: impl FnMut(String),
    ) -> Result<(), String> {
        self.command("input_audio_buffer.clear").await?;
        loop {
            match self.next_event().await {
                Ok(Event::Cleared) => return Ok(()),
                Ok(
                    Event::Committed { item_id }
                    | Event::Delta { item_id, .. }
                    | Event::Completed { item_id, .. },
                )
                | Err(Error::TranscriptionFailed { item_id, .. }) => discard_item(item_id),
                Err(error) => return Err(error.to_string()),
            }
        }
    }

    pub(crate) async fn next_event(&mut self) -> Result<Event, Error> {
        tokio::select! {
            biased;
            event = self.events.recv() => event.unwrap_or(Err(Error::Disconnected)),
            () = self.disconnected.notified() => Err(Error::Disconnected),
            () = async {
                match self.expires {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => Err(Error::Provider("The transcription provider's call limit was reached.".into())),
        }
    }

    pub(crate) async fn close(&self) {
        let _ = self.peer.close().await;
    }
}

fn install_crypto_provider() {
    // WebRTC's DTLS and the CLI's HTTPS stack enable different Rustls
    // providers. Respect an existing choice, otherwise select the CLI's.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_offer_closes_the_peer_before_returning() {
        let peer = WebRtcTranscription::new_peer().await.unwrap();
        let cancelling = Notify::new();
        let connection = WebRtcTranscription::connect_peer(
            peer.clone(),
            async |_| {
                cancelling.notify_one();
                std::future::pending().await
            },
            cancelling.notified(),
            Duration::from_secs(4),
        );
        let result = tokio::time::timeout(Duration::from_secs(2), connection)
            .await
            .expect("abandoned offers should stop on cancellation")
            .unwrap();
        assert!(result.is_none());
        assert_eq!(peer.connection_state(), RTCPeerConnectionState::Closed);
    }

    #[tokio::test]
    async fn audio_yields_a_delta_before_commit_and_a_final_after() {
        install_crypto_provider();
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut media = MediaEngine::default();
            media.register_default_codecs().unwrap();
            let server = APIBuilder::new()
                .with_media_engine(media)
                .build()
                .new_peer_connection(RTCConfiguration::default())
                .await
                .unwrap();
            let received_audio = Arc::new(Notify::new());
            let audio = received_audio.clone();
            server.on_track(Box::new(move |track, _, _| {
                let audio = audio.clone();
                Box::pin(async move {
                    let (packet, _) = track.read_rtp().await.unwrap();
                    assert!(!packet.payload.is_empty());
                    audio.notify_one();
                })
            }));
            server.on_data_channel(Box::new(move |data| {
                let audio = received_audio.clone();
                Box::pin(async move {
                    let updates = data.clone();
                    data.on_message(Box::new(move |message| {
                        let updates = updates.clone();
                        Box::pin(async move {
                            let value: serde_json::Value =
                                serde_json::from_slice(&message.data).unwrap();
                            if value["type"] == "input_audio_buffer.clear" {
                                updates.send_text(r#"{"type":"input_audio_buffer.committed","item_id":"old"}"#.to_string()).await.unwrap();
                                updates.send_text(r#"{"type":"input_audio_buffer.cleared"}"#.to_string()).await.unwrap();
                                return;
                            }
                            assert_eq!(value["type"], "input_audio_buffer.commit");
                            updates.send_text(r#"{"type":"input_audio_buffer.committed","item_id":"one"}"#.to_string()).await.unwrap();
                            updates.send_text(r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"one","transcript":"Hello there."}"#.to_string()).await.unwrap();
                        })
                    }));
                    let updates = data.clone();
                    data.on_open(Box::new(move || Box::pin(async move {
                        audio.notified().await;
                        updates.send_text(r#"{"type":"conversation.item.input_audio_transcription.delta","item_id":"one","delta":"Hello"}"#.to_string()).await.unwrap();
                    })));
                })
            }));
            let mut client = WebRtcTranscription::connect(async |offer| {
                server
                    .set_remote_description(RTCSessionDescription::offer(offer).unwrap())
                    .await
                    .unwrap();
                let mut gathering = server.gathering_complete_promise().await;
                let answer = server.create_answer(None).await.unwrap();
                server.set_local_description(answer).await.unwrap();
                gathering.recv().await;
                Ok(TranscriptionAnswer {
                    sdp: server.local_description().await.unwrap().sdp,
                    max_seconds: Some(60),
                })
            }, std::future::pending(), Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();

            client.append(&[0; 960]).await.unwrap();
            // The provider must send the first words before we commit the audio.
            assert_eq!(
                client.next_event().await.unwrap(),
                Event::Delta { item_id: "one".into(), delta: "Hello".into() },
            );
            client.command("input_audio_buffer.commit").await.unwrap();
            assert_eq!(
                client.next_event().await.unwrap(),
                Event::Committed { item_id: "one".into() },
            );
            assert_eq!(
                client.next_event().await.unwrap(),
                Event::Completed { item_id: "one".into(), transcript: "Hello there.".into() },
            );
            let mut discarded = Vec::new();
            client.clear(|id| discarded.push(id)).await.unwrap();
            assert_eq!(discarded, ["old"]);

            client.close().await;
            server.close().await.unwrap();
        })
        .await
        .expect("transcription peer test timed out");
    }
}
