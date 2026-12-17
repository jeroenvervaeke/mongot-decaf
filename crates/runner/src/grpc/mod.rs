//! A gRPC client that plays `mongod` calling mongot: raw OP_MSG and BSON on hand-built methods.

mod client;
mod codec;
pub mod opmsg;

pub use client::{
    CallStream, ChannelOptions, ClientTls, ClosedStatus, GrpcClient, GrpcError, Received,
    UnaryReply,
};

/// The wire version the client sends on `mongodb.CommandService`, the highest mongot accepts.
pub const WIRE_VERSION: &str = "26";

/// The gRPC method paths mongot serves.
pub mod paths {
    pub const COMMAND: &str = "/mongodb.CommandService/UnauthenticatedCommandStream";
    pub const COMMAND_AUTHENTICATED: &str = "/mongodb.CommandService/AuthenticatedCommandStream";
    pub const SEARCH: &str = "/mongodb.BsonCommandService/search";
    pub const VECTOR_SEARCH: &str = "/mongodb.BsonCommandService/vectorSearch";
    pub const MANAGE: &str = "/mongodb.BsonCommandService/manageSearchIndex";
}

/// The canonical name of a gRPC status code, as scenarios write it.
pub fn code_name(code: tonic::Code) -> &'static str {
    match code {
        tonic::Code::Ok => "OK",
        tonic::Code::Cancelled => "CANCELLED",
        tonic::Code::Unknown => "UNKNOWN",
        tonic::Code::InvalidArgument => "INVALID_ARGUMENT",
        tonic::Code::DeadlineExceeded => "DEADLINE_EXCEEDED",
        tonic::Code::NotFound => "NOT_FOUND",
        tonic::Code::AlreadyExists => "ALREADY_EXISTS",
        tonic::Code::PermissionDenied => "PERMISSION_DENIED",
        tonic::Code::ResourceExhausted => "RESOURCE_EXHAUSTED",
        tonic::Code::FailedPrecondition => "FAILED_PRECONDITION",
        tonic::Code::Aborted => "ABORTED",
        tonic::Code::OutOfRange => "OUT_OF_RANGE",
        tonic::Code::Unimplemented => "UNIMPLEMENTED",
        tonic::Code::Internal => "INTERNAL",
        tonic::Code::Unavailable => "UNAVAILABLE",
        tonic::Code::DataLoss => "DATA_LOSS",
        tonic::Code::Unauthenticated => "UNAUTHENTICATED",
    }
}
