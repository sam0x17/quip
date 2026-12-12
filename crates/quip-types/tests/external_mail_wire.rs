//! External mail on the wire (gent-host): what a same-version peer from
//! before it reads, and the shapes this build writes.

use quip_types::*;
use serde::Deserialize;
use serde_json::json;

/// `AgentMailOrigin` as a build before external mail declared it.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum EarlierOrigin {
    User,
    Agent,
    System,
    #[serde(other)]
    Unknown,
}

/// The fields of `AgentMailContext` a build before external mail read.
#[derive(Debug, Deserialize)]
struct EarlierContext {
    id: MailId,
    origin: EarlierOrigin,
    #[serde(default)]
    quiet: bool,
}

/// `MailLine` as a build before external mail declared it, in part.
#[derive(Debug, Deserialize)]
struct EarlierLine {
    origin: EarlierOrigin,
    from: SessionId,
    to: SessionId,
}

fn external_context(id: MailId) -> AgentMailContext {
    let mut context = AgentMailContext::new(id, id, AgentMailOrigin::External);
    context.external = Some(ExternalMail {
        label: "gent:alice@anza".into(),
        message_id: "0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5f".parse().unwrap(),
        expects_reply: true,
    });
    context
}

#[test]
fn an_earlier_peer_reads_external_mail_as_unknown_origin() {
    let id = MailId::new();
    let value = serde_json::to_value(external_context(id)).unwrap();
    assert_eq!(value["origin"], "external");
    assert_eq!(
        value["external"],
        json!({
            "label": "gent:alice@anza",
            "message_id": "0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5f",
            "expects_reply": true,
        })
    );
    let earlier: EarlierContext = serde_json::from_value(value).unwrap();
    assert_eq!(earlier.id, id);
    assert_eq!(earlier.origin, EarlierOrigin::Unknown);
    assert!(!earlier.quiet);

    // The journal event that links the context decodes too.
    let event = serde_json::to_value(Event::AgentMailLinked(external_context(id))).unwrap();
    let linked: Event = serde_json::from_value(event).unwrap();
    assert!(matches!(linked, Event::AgentMailLinked(context)
        if context.origin == AgentMailOrigin::External));

    let session = SessionId::new();
    let line = MailLine {
        id,
        kind: MailKind::Update,
        origin: AgentMailOrigin::External,
        from: session,
        from_name: "chat".into(),
        to: session,
        to_name: "chat".into(),
        preview: "Hello.".into(),
        accepted_at: Some(1),
        read: false,
        undelivered: None,
        waiting: false,
        external: external_context(id).external,
    };
    let earlier: EarlierLine =
        serde_json::from_value(serde_json::to_value(&line).unwrap()).unwrap();
    assert_eq!(earlier.origin, EarlierOrigin::Unknown);
    assert_eq!((earlier.from, earlier.to), (session, session));
}

#[test]
fn mail_without_an_external_sender_keeps_its_earlier_shape() {
    let id = MailId::new();
    let context = AgentMailContext::new(id, id, AgentMailOrigin::Agent);
    let value = serde_json::to_value(&context).unwrap();
    assert!(value.get("external").is_none(), "{value}");
    assert_eq!(
        value,
        json!({"id": id, "correlation_id": id, "origin": "agent"})
    );
    let back: AgentMailContext = serde_json::from_value(value).unwrap();
    assert_eq!(back, context);
}

#[test]
fn an_external_sender_without_the_reply_flag_expects_none() {
    let sender: ExternalMail = serde_json::from_value(json!({
        "label": "gent:bob",
        "message_id": "0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5f",
    }))
    .unwrap();
    assert!(!sender.expects_reply);
}
