#![cfg(all(feature = "client", feature = "server"))]

//! The session RPC against a daemon in this process: startup, `rpc_ready`,
//! the read commands, `hello`, `ping`, `cancel`, the ephemeral anchor, the
//! event stream, the commands that bind, rename, delete and export chats or
//! change their models, `compact`, and turns: prompts, queued messages,
//! `abort` and SIGINT, `clear_queue` and `resume_run`. The host's stdin and
//! stdout are in-memory pipes; the model endpoint is a local fake.
//! Extension commands through `prompt` are in `rpc_extensions`, which
//! builds the example extension from the workspace.

use quip_runtime::{
    Client, RuntimeError,
    chat_setup::PreparedSetup,
    rpc::{RpcExit, RpcOptions, RpcSelection, RpcSignal, RpcStartError, RpcTuning, serve_rpc},
};
use quip_types::*;
use serde_json::{Value, json};
use std::{collections::HashMap, fs, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::sleep,
};

#[path = "rpc/support.rs"]
mod support;
use support::*;

#[path = "rpc/ephemeral.rs"]
mod ephemeral;
#[path = "rpc/events.rs"]
mod events;
#[path = "rpc/fixtures.rs"]
mod fixtures;
#[path = "rpc/jobs.rs"]
mod jobs;
#[path = "rpc/reads.rs"]
mod reads;
#[path = "rpc/sessions.rs"]
mod sessions;
#[path = "rpc/startup.rs"]
mod startup;
#[path = "rpc/turns.rs"]
mod turns;
