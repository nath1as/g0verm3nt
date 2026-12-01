use std::collections::VecDeque;

use agd_proto::{IpcRequest, IpcResponse};

use crate::{ClientError, Result, Transport};

/// In-memory transport with scripted responses that records every request.
#[derive(Debug, Default)]
pub struct MockTransport {
    responses: VecDeque<Result<IpcResponse>>,
    requests: Vec<IpcRequest>,
}

impl MockTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue a successful response.
    pub fn push_response(&mut self, resp: IpcResponse) -> &mut Self {
        self.responses.push_back(Ok(resp));
        self
    }

    /// Queue an error result.
    pub fn push_error(&mut self, err: ClientError) -> &mut Self {
        self.responses.push_back(Err(err));
        self
    }

    /// Requests seen so far, in order.
    pub fn requests(&self) -> &[IpcRequest] {
        &self.requests
    }
}

impl Transport for MockTransport {
    async fn request(&mut self, req: IpcRequest) -> Result<IpcResponse> {
        self.requests.push(req);
        self.responses
            .pop_front()
            .unwrap_or(Err(ClientError::ConnectionClosed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scripted_responses_and_recorded_requests() {
        let mut t = MockTransport::new();
        t.push_response(IpcResponse::Pong {
            continuum_idle: true,
        });
        let r = t.request(IpcRequest::Ping).await.unwrap();
        assert!(matches!(r, IpcResponse::Pong { continuum_idle: true }));
        assert!(matches!(t.requests(), [IpcRequest::Ping]));
        assert!(matches!(
            t.request(IpcRequest::Ping).await,
            Err(ClientError::ConnectionClosed)
        ));
    }
}
