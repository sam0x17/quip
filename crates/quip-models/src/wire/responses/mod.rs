//! OpenAI Responses over HTTP (EP §5.3): the request builder, the SSE
//! mapping and the error classification, for any endpoint that speaks the
//! public Responses shape.

pub mod error;
pub mod request;
pub mod sse;
