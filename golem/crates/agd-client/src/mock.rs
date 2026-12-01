use std::collections::VecDeque;

use agd_proto::{Frame, Request, Response};

use crate::{ClientError, Result, Transport};

enum Scripted {
    /// A frame delivered exactly as given.
    Frame(Frame),
    /// A response whose `id` is filled in with the id of the last request sent.
    Response(Response),
    Error(ClientError),
}

/// In-memory transport with scripted incoming frames that records every frame sent.
///
/// An exhausted script behaves like a closed connection (`recv` returns `Ok(None)`).
#[derive(Default)]
pub struct MockTransport {
    script: VecDeque<Scripted>,
    sent: Vec<Frame>,
    last_req_id: u64,
}

impl MockTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue a `res` frame answering whichever request was sent last.
    pub fn push_response(&mut self, resp: Response) -> &mut Self {
        self.script.push_back(Scripted::Response(resp));
        self
    }

    /// Queue an arbitrary frame (`evt`, `sreq`, a `res` with an explicit id, ...).
    pub fn push_frame(&mut self, frame: Frame) -> &mut Self {
        self.script.push_back(Scripted::Frame(frame));
        self
    }

    /// Queue an error result for `recv`.
    pub fn push_error(&mut self, err: ClientError) -> &mut Self {
        self.script.push_back(Scripted::Error(err));
        self
    }

    /// Every frame sent so far, in order.
    pub fn sent_frames(&self) -> &[Frame] {
        &self.sent
    }

    /// Bodies of the `req` frames sent so far, in order.
    pub fn requests(&self) -> Vec<&Request> {
        self.sent
            .iter()
            .filter_map(|f| match f {
                Frame::Req { body, .. } => Some(body),
                _ => None,
            })
            .collect()
    }
}

impl Transport for MockTransport {
    async fn send(&mut self, frame: Frame) -> Result<()> {
        if let Frame::Req { id, .. } = &frame {
            self.last_req_id = *id;
        }
        self.sent.push(frame);
        Ok(())
    }

    async fn recv(&mut self) -> Result<Option<Frame>> {
        match self.script.pop_front() {
            None => Ok(None),
            Some(Scripted::Frame(f)) => Ok(Some(f)),
            Some(Scripted::Response(body)) => Ok(Some(Frame::Res {
                id: self.last_req_id,
                body,
            })),
            Some(Scripted::Error(e)) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Client, ServerMessage};
    use agd_proto::{ClientInfo, SequencedTurnEvent, TurnEventKind};
    use serde_json::json;

    fn welcome() -> Response {
        Response::Welcome {
            protocol_version: 1,
            server_version: "0.1.0".into(),
            capabilities: vec!["infer".into(), "future-thing".into()],
            continuum_id: "abcd".into(),
            latest_event_id: Some(41),
        }
    }

    fn event(id: u64) -> SequencedTurnEvent {
        SequencedTurnEvent {
            event_id: id,
            timestamp_ms: 1,
            kind: TurnEventKind::TurnStarted { exchange_seq: 1 },
        }
    }

    #[tokio::test]
    async fn scripted_responses_and_recorded_requests() {
        let mut t = MockTransport::new();
        t.push_response(Response::Pong {
            continuum_idle: true,
        });
        let mut c = Client::new(t);
        assert!(c.ping().await.unwrap());
        assert!(matches!(c.transport().requests()[..], [Request::Ping]));
        assert!(matches!(
            c.request(Request::Ping).await,
            Err(ClientError::ConnectionClosed)
        ));
    }

    #[tokio::test]
    async fn connect_sends_hello_as_id_1_and_returns_welcome() {
        let mut t = MockTransport::new();
        t.push_response(welcome());
        let (c, w) = Client::connect(t, ClientInfo::new("golem", "0.1.0"))
            .await
            .unwrap();
        assert_eq!(w.latest_event_id, Some(41));
        assert_eq!(w.continuum_id, "abcd");
        assert_eq!(w.capabilities.len(), 2);
        match c.transport().sent_frames() {
            [
                Frame::Req {
                    id: 1,
                    body:
                        Request::Hello {
                            protocol_version: 1,
                            client,
                            ..
                        },
                },
            ] => assert_eq!(client.name, "golem"),
            other => panic!("unexpected frames {other:?}"),
        }
    }

    #[tokio::test]
    async fn connect_surfaces_refusal() {
        let mut t = MockTransport::new();
        t.push_response(Response::Error {
            code: "unsupported_protocol_version".into(),
            message: "server speaks 1; client sent 1".into(),
        });
        match Client::connect(t, ClientInfo::new("golem", "0.1.0")).await {
            Err(ClientError::Remote { code, .. }) => {
                assert_eq!(code, "unsupported_protocol_version")
            }
            other => panic!("unexpected {:?}", other.map(|_| ())),
        }
    }

    #[tokio::test]
    async fn request_buffers_events_and_unknown_sreq_gets_unsupported_cres() {
        let mut t = MockTransport::new();
        t.push_frame(Frame::Evt {
            id: 5,
            body: event(5),
        });
        t.push_frame(Frame::Sreq {
            id: 1,
            body: json!({"op": "mystery"}),
        });
        t.push_response(Response::Pong {
            continuum_idle: false,
        });
        let mut c = Client::new(t);
        c.subscribed = true;
        assert!(!c.ping().await.unwrap());
        // The sreq was answered automatically with an unsupported cres.
        match c.transport().sent_frames() {
            [Frame::Req { .. }, Frame::Cres { id: 1, body }] => {
                assert_eq!(body["error"]["code"], "unsupported");
            }
            other => panic!("unexpected frames {other:?}"),
        }
        // The event was buffered for next_event.
        assert_eq!(
            c.next_event().await.unwrap(),
            Some(ServerMessage::Event(event(5)))
        );
        assert_eq!(c.next_event().await.unwrap(), None);
    }

    #[tokio::test]
    async fn sreq_surfaced_when_handled_by_caller() {
        let mut t = MockTransport::new();
        t.push_frame(Frame::Sreq {
            id: 3,
            body: json!({"op": "x"}),
        });
        let mut c = Client::new(t);
        c.set_handle_server_requests(true);
        let msg = c.next_event().await.unwrap().unwrap();
        assert_eq!(
            msg,
            ServerMessage::Request {
                id: 3,
                body: json!({"op": "x"})
            }
        );
        c.respond(3, json!({"ok": true})).await.unwrap();
        assert!(matches!(
            c.transport().sent_frames(),
            [Frame::Cres { id: 3, .. }]
        ));
    }

    fn subscribed(events: Vec<SequencedTurnEvent>) -> Response {
        Response::Subscribed {
            latest_event_id: events.last().map(|e| e.event_id),
            events,
            gap_detected: false,
            snapshot: None,
        }
    }

    #[tokio::test]
    async fn events_while_not_subscribed_are_dropped() {
        let mut t = MockTransport::new();
        t.push_frame(Frame::Evt {
            id: 5,
            body: event(5),
        });
        t.push_response(Response::Pong {
            continuum_idle: true,
        });
        let mut c = Client::new(t);
        assert!(c.ping().await.unwrap());
        assert!(!c.is_subscribed());
        assert_eq!(c.next_event().await.unwrap(), None);
    }

    #[tokio::test]
    async fn subscribe_sends_since_and_enables_events() {
        let mut t = MockTransport::new();
        t.push_response(subscribed(vec![event(3), event(4)]));
        t.push_frame(Frame::Evt {
            id: 5,
            body: event(5),
        });
        let mut c = Client::new(t);
        let sub = c.subscribe(Some(2)).await.unwrap();
        assert_eq!(sub.events.len(), 2);
        assert!(c.is_subscribed());
        assert!(matches!(
            c.transport().requests()[..],
            [Request::Subscribe {
                since_event_id: Some(2)
            }]
        ));
        assert_eq!(
            c.next_event().await.unwrap(),
            Some(ServerMessage::Event(event(5)))
        );
    }

    #[tokio::test]
    async fn pending_overflow_drops_oldest_and_surfaces_one_gap() {
        let mut t = MockTransport::new();
        t.push_response(subscribed(vec![]));
        for id in 1..=10u64 {
            t.push_frame(Frame::Evt {
                id,
                body: event(id),
            });
        }
        t.push_response(Response::Pong {
            continuum_idle: true,
        });
        let mut c = Client::new(t);
        c.subscribe(None).await.unwrap();
        c.set_pending_capacity(4);
        assert!(c.ping().await.unwrap());
        let mut got = Vec::new();
        while let Some(ServerMessage::Event(e)) = c.next_event().await.unwrap() {
            got.push(e);
        }
        assert!(matches!(
            got[0].kind,
            TurnEventKind::Gap {
                latest_event_id: Some(10)
            }
        ));
        assert_eq!(
            got.iter()
                .filter(|e| matches!(e.kind, TurnEventKind::Gap { .. }))
                .count(),
            1
        );
        // The newest events survive, in order.
        let ids: Vec<u64> = got[1..].iter().map(|e| e.event_id).collect();
        assert_eq!(ids.last(), Some(&10));
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
        assert!(ids.len() <= 4);
    }
}
