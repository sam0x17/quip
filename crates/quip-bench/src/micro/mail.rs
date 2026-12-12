//! `mail`: mailbox commands in the journal and over the daemon's socket.
//!
//! Mail goes between a chat and a child chat of the same root through
//! `Command::SendMail`, the journal command every agent message ends in.
//! `daemon_send_rtt` sends it over the socket as `Execute`: a coordinated
//! agent's `AgentCommand::Send` needs a model endpoint, wakes the recipient
//! into a model turn, and stops at 256 unread messages, so its round trip is
//! measured with the turns it starts, by the `mail.wake_claim` scenario
//! (`scenarios::mail`).

use super::{Case, Context, Throughput, current_thread, ipc, timed, timed_async};
use crate::{Error, synth::Profile};
use quip_runtime::now_ms;
use quip_store::Store;
use quip_types::{
    AgentMail, BranchId, ClientAction, Command, CommandRequest, MailId, MailKind, ServerResult,
    SessionId,
};
use std::{hint::black_box, sync::LazyLock};

/// The body of every benchmark message: 1 KiB of text.
static BODY: LazyLock<String> = LazyLock::new(|| {
    "Status: the parser accepts ranges now; the renderer is next. "
        .repeat(17)
        .chars()
        .take(1024)
        .collect()
});

fn mail(from: SessionId, to: SessionId) -> Command {
    Command::SendMail {
        mail: AgentMail {
            id: MailId::new(),
            from,
            to,
            reply_to: None,
            kind: MailKind::Update,
            body: BODY.clone(),
            attachments: Vec::new(),
        },
        lease: None,
    }
}

/// A chat named `name` in `cwd`, under `parent` if given.
fn create(name: &str, cwd: &str, parent: Option<SessionId>) -> (SessionId, Command) {
    let id = SessionId::new();
    let command = Command::CreateSession {
        id,
        branch_id: BranchId::new(),
        parent_id: parent,
        cwd: cwd.into(),
        name: name.into(),
        environment: None,
        tools: None,
    };
    (id, command)
}

fn execute(store: &mut Store, command: Command) -> Result<(), Error> {
    store.execute(&CommandRequest::new(command), now_ms())?;
    Ok(())
}

pub(super) fn cases(context: &Context) -> Result<Vec<Case>, Error> {
    let fixture = context.fixture(Profile::Long)?;
    let cwd = fixture.project().display().to_string();
    let state = context.state(&fixture, "mail-store")?;
    let mut store = Store::open(state.join("journal.sqlite3"))?;
    let (parent, command) = create("Mail sender", &cwd, None);
    execute(&mut store, command)?;
    let (child, command) = create("Mail recipient", &cwd, Some(parent));
    execute(&mut store, command)?;
    let (reader, command) = create("Mail reader", &cwd, Some(parent));
    execute(&mut store, command)?;
    let held = context.scale().pick(20, 1_000);
    for _ in 0..held {
        execute(&mut store, mail(parent, reader))?;
    }
    let read = Store::open(state.join("journal.sqlite3"))?;
    let mut cases = vec![Case::new(
        "store_send/1kib",
        Some(Throughput::Elements(1)),
        move |iterations| {
            timed(iterations, || {
                black_box(
                    store
                        .execute(&CommandRequest::new(mail(parent, child)), now_ms())
                        .expect("SendMail"),
                );
            })
        },
    )];
    cases.push(Case::new(
        "store_read_consume",
        Some(Throughput::Elements(held)),
        move |iterations| {
            timed(iterations, || {
                let mut after = 0;
                loop {
                    let page = read.read_mail(reader, after, 100).expect("read_mail");
                    let Some(last) = page.last() else {
                        break;
                    };
                    after = last.sequence;
                    black_box(page);
                }
            })
        },
    ));

    let daemon = ipc::Daemon::start(&fixture)?;
    drop(fixture);
    let runtime = current_thread()?;
    let mut client = daemon.connect(&runtime)?;
    let (parent, sender) = create("Mail sender", &cwd, None);
    let (child, recipient) = create("Mail recipient", &cwd, Some(parent));
    runtime.block_on(async {
        for command in [sender, recipient] {
            let outcome = ipc::ask(
                &mut client,
                ClientAction::Execute(Box::new(CommandRequest::new(command))),
            )
            .await;
            assert!(matches!(outcome, ServerResult::Command(_)), "{outcome:?}");
        }
    });
    cases.push(Case::new(
        "daemon_send_rtt",
        Some(Throughput::Elements(1)),
        move |iterations| {
            // A connection idle for a minute closes, so each run has its own.
            let mut client = daemon.clients(&runtime, 1).remove(0);
            timed_async(&runtime, iterations, async || {
                black_box(
                    ipc::ask(
                        &mut client,
                        ClientAction::Execute(Box::new(CommandRequest::new(mail(parent, child)))),
                    )
                    .await,
                );
            })
        },
    ));
    Ok(cases)
}
