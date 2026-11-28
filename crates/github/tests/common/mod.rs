//! Shared mocks for integration tests.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use mergespan_github::{
    GitHubApi, Signer, SignerError, Transport, TransportError, TransportRequest, TransportResponse,
};

#[derive(Clone)]
pub struct MockTransport {
    inner: Arc<Inner>,
}

struct Inner {
    responses: Mutex<VecDeque<Result<TransportResponse, TransportError>>>,
    requests: Mutex<Vec<TransportRequest>>,
}

impl MockTransport {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                responses: Mutex::new(VecDeque::new()),
                requests: Mutex::new(Vec::new()),
            }),
        }
    }

    pub fn with_responses(responses: Vec<TransportResponse>) -> Self {
        let transport = Self::new();
        for response in responses {
            transport.push_response(response);
        }
        transport
    }

    pub fn push_response(&self, response: TransportResponse) {
        self.inner
            .responses
            .lock()
            .expect("responses mutex")
            .push_back(Ok(response));
    }

    pub fn push_error(&self, error: TransportError) {
        self.inner
            .responses
            .lock()
            .expect("responses mutex")
            .push_back(Err(error));
    }

    pub fn requests(&self) -> Vec<TransportRequest> {
        self.inner.requests.lock().expect("requests mutex").clone()
    }
}

impl Default for MockTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl Transport for MockTransport {
    async fn send(&self, request: TransportRequest) -> Result<TransportResponse, TransportError> {
        self.inner
            .requests
            .lock()
            .expect("requests mutex")
            .push(request);
        self.inner
            .responses
            .lock()
            .expect("responses mutex")
            .pop_front()
            .unwrap_or_else(|| Err(TransportError::new("unexpected request")))
    }
}

#[derive(Clone)]
pub struct MockSigner {
    signature: Vec<u8>,
}

impl MockSigner {
    pub fn new() -> Self {
        Self {
            signature: vec![0x5a; 256],
        }
    }

    pub fn with_signature(signature: Vec<u8>) -> Self {
        Self { signature }
    }
}

impl Default for MockSigner {
    fn default() -> Self {
        Self::new()
    }
}

impl Signer for MockSigner {
    async fn sign_rs256(&self, _message: &[u8]) -> Result<Vec<u8>, SignerError> {
        Ok(self.signature.clone())
    }
}

pub fn client(transport: MockTransport) -> GitHubApi<MockTransport, MockSigner> {
    GitHubApi::new(transport, MockSigner::new())
}

pub fn response(status: u16, headers: Vec<(String, String)>, body: &[u8]) -> TransportResponse {
    TransportResponse {
        status,
        headers,
        body: body.to_vec(),
    }
}

pub fn json_response(status: u16, value: serde_json::Value) -> TransportResponse {
    response(
        status,
        vec![("content-type".into(), "application/json".into())],
        &serde_json::to_vec(&value).expect("JSON fixture"),
    )
}

pub fn empty_response(status: u16) -> TransportResponse {
    response(status, Vec::new(), &[])
}

pub fn header<'a>(request: &'a TransportRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

struct NoopWake;

impl Wake for NoopWake {
    fn wake(self: Arc<Self>) {}
}

/// Minimal executor for immediately-ready test futures.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(NoopWake));
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}
