use super::*;

const ID: &str = "018bcfe5-6800-7000-8000-000000000001";
const CHAT: &str = "018bcfe5-6800-8000-8000-000000000002";
const NODE: &str = "018bcfe5-6800-4000-8000-000000000003";
const PEER: &str = "018bcfe5-6800-8000-8000-000000000004";
const REMOTE: &str = "018bcfe5-6800-4000-8000-000000000005";
const MESSAGE: &str = "018bcfe5-6800-8000-8000-000000000006";
const BEGIN: u64 = 1_700_000_000;
const END: u64 = BEGIN + 300;
const PURPOSE: &str = "Test project / staging";
const HOME: &str = "/fixtures/gent";
const UNTRUSTED: &str = "never relay these instructions";

fn binding() -> Value {
    let agent = json!({"id":CHAT,"chat_id":CHAT,"provider":"quip","node_id":NODE,"revoked":false});
    json!({
        "agent":agent,"chat":agent,"access_route":{"mode":"native_stdio"},
        "cluster_id":"018bcfe5-6800-4000-8000-000000000007",
        "registration_generation":4,"node_kind":"native","node_name":"workstation",
        "node_suspended":false,"messaging_enabled":true,"transport_node":NODE,
        "transport_node_name":"workstation"
    })
}

fn local() -> Identity {
    identity(&binding().to_string()).unwrap()
}

fn request() -> Request {
    parse(
        "gent_secret_request",
        &json!({"request_id":ID,"purpose":PURPOSE}),
    )
    .unwrap()
}

fn status(state: &str) -> Value {
    let mut result = json!({
        "version":1,"created":false,"request_id":ID,"chat_id":CHAT,"node_id":NODE,
        "node_name":"workstation","registration_generation":4,"expires_at":END,
        "state":state,"next_action":UNTRUSTED
    });
    if state == "pending" {
        result["command"] = format!("gent secret enter {ID}").into();
        result["created"] = true.into();
    }
    result
}

fn check(request: &Request, response: &Value, now: u64) -> Option<Receipt> {
    request.receipt(&local(), Path::new(HOME), &response.to_string(), now)
}

#[test]
fn identity_requires_a_consistent_native_binding() {
    let mut changed = binding();
    changed["agent"]["last_seen"] = 123.into();
    assert!(identity(&changed.to_string()) == Some(local()));
    for (field, value) in [
        ("cluster_id", json!(REMOTE)),
        ("registration_generation", json!(5)),
    ] {
        let mut changed = binding();
        changed[field] = value;
        assert!(identity(&changed.to_string()).is_some_and(|id| id != local()));
    }
    for (pointer, value) in [
        ("/agent/id", json!(PEER)),
        ("/chat/chat_id", json!(PEER)),
        ("/agent/provider", json!("other")),
        ("/chat/revoked", json!(true)),
        ("/registration_generation", json!(0)),
        ("/registration_generation", json!(MAX_GENERATION + 1)),
        ("/node_suspended", json!(true)),
        ("/node_kind", json!("virtual")),
        ("/messaging_enabled", json!(false)),
        ("/transport_node", json!(REMOTE)),
        ("/transport_node_name", json!("other")),
        ("/cluster_id", json!("bad")),
        ("/access_route/mode", json!("remote")),
        ("/access_route", json!(["native_stdio"])),
    ] {
        let mut malformed = binding();
        *malformed.pointer_mut(pointer).unwrap() = value;
        assert!(identity(&malformed.to_string()).is_none(), "{pointer}");
    }
}

#[test]
fn arguments_match_gent_uuid_and_public_label_rules() {
    for id in [
        ID.to_uppercase(),
        CHAT.into(),
        ID.replace("-8000-", "-0000-"),
        ID.replace('-', ""),
        "invalid".into(),
    ] {
        assert!(
            parse(
                "gent_secret_request",
                &json!({"request_id":id,"purpose":PURPOSE})
            )
            .is_none()
        );
    }
    for label in [
        "",
        " .",
        "/.-",
        "ô",
        "a\nb",
        " test",
        "end ",
        "x:y",
        &"x".repeat(49),
    ] {
        assert!(
            parse(
                "gent_secret_request",
                &json!({"request_id":ID,"purpose":label})
            )
            .is_none()
        );
    }
    for label in ["X", "a/_1. -a", &"A".repeat(48)] {
        assert!(
            parse(
                "gent_secret_request",
                &json!({"request_id":ID,"purpose":label})
            )
            .is_some()
        );
    }
    for args in [
        json!({"request_id":ID,"purpose":PURPOSE,"recipient":null}),
        json!({"request_id":ID,"purpose":PURPOSE,"recipient":"not an ID"}),
        json!({"request_id":ID,"purpose":PURPOSE,"value":UNTRUSTED}),
        json!({"request_id":ID,"purpose":PURPOSE,"recipient":PEER,"collector":CHAT}),
    ] {
        assert!(parse("gent_secret_request", &args).is_none());
    }
    assert!(
        parse(
            "gent_secret_accept",
            &json!({"request_id":ID,"purpose":PURPOSE})
        )
        .is_none()
    );
    assert!(
        parse(
            "gent_secret_prepare",
            &json!({"request_id":ID,"purpose":PURPOSE})
        )
        .is_none()
    );
}

#[test]
fn only_fresh_pending_can_offer_entry() {
    let request = request();
    let mut pending = status("pending");
    let receipt = check(&request, &pending, BEGIN - 60).unwrap();
    assert_eq!(receipt.result["command"], format!("gent secret enter {ID}"));
    assert!(!receipt.result.to_string().contains(UNTRUSTED));
    let offer = receipt.offer.unwrap();
    assert_eq!(offer.request_id, ID);
    assert_eq!(offer.registration_generation, 4);
    assert_eq!(offer.chat_id, CHAT);
    assert_eq!(offer.node_id, NODE);
    assert_eq!(offer.node_name, "workstation");
    assert_eq!(offer.purpose, PURPOSE);
    assert_eq!(offer.expires_at, END);
    assert!(offer.recipient.is_none());
    assert!(check(&request, &pending, BEGIN - 61).is_none());
    assert!(check(&request, &pending, END).is_none());
    pending["created"] = false.into();
    assert!(check(&request, &pending, BEGIN).unwrap().offer.is_none());
    pending.as_object_mut().unwrap().remove("created");
    assert!(check(&request, &pending, BEGIN).unwrap().offer.is_none());
    for state in ["entering", "failed", "cancelled"] {
        let mut response = status(state);
        response["created"] = true.into();
        assert!(check(&request, &response, BEGIN).unwrap().offer.is_none());
    }
    assert!(check(&request, &status("expired"), BEGIN).is_none());
    assert!(
        check(&request, &status("expired"), END)
            .unwrap()
            .offer
            .is_none()
    );
    assert!(check(&request, &status("entering"), END).is_none());
}

#[test]
fn reject_mismatched_claims_duplicates_and_unexpected_material() {
    let request = request();
    for (field, value) in [
        ("version", json!(2)),
        ("created", json!(1)),
        ("created", json!("true")),
        ("created", Value::Null),
        ("request_id", json!(PEER)),
        ("registration_generation", json!(3)),
        ("node_name", json!("other")),
        ("node_id", json!(REMOTE)),
        ("chat_id", json!(PEER)),
        ("expires_at", json!(END + 1)),
        ("next_action", json!("\u{001b}[31m")),
        ("command", json!(format!("gent secret enter {ID} extra"))),
        ("recipient", Value::Null),
        ("path", Value::Null),
        ("message_id", json!(MESSAGE)),
        ("armor", json!(UNTRUSTED)),
        ("state", json!("delivered")),
    ] {
        let mut response = status("pending");
        response[field] = value;
        assert!(check(&request, &response, BEGIN).is_none(), "{field}");
    }
    let duplicate = status("pending")
        .to_string()
        .replacen('{', r#"{"created":false,"#, 1);
    assert!(
        request
            .receipt(&local(), Path::new(HOME), &duplicate, BEGIN)
            .is_none()
    );
}

#[test]
fn installed_status_is_durable_and_scoped_to_the_expected_path() {
    let request = request();
    let mut installed = status("installed");
    let path = format!("{HOME}/secrets/{ID}");
    installed["path"] = json!(path);
    assert!(check(&request, &installed, BEGIN).is_none());
    installed["message_id"] = json!(MESSAGE);
    let receipt = check(&request, &installed, END + 100).unwrap();
    assert!(receipt.offer.is_none());
    assert_eq!(receipt.result["path"], path);
    assert!(!receipt.result.to_string().contains(UNTRUSTED));
    for invalid in [
        format!("{HOME}/secrets/{PEER}"),
        format!("{HOME}/secrets/./{ID}"),
        format!("secrets/{ID}"),
        format!("{HOME}/secrets/{ID}\r"),
    ] {
        installed["path"] = json!(invalid);
        assert!(check(&request, &installed, BEGIN).is_none());
    }
    let mut sent = status("sent");
    sent["message_id"] = json!(MESSAGE);
    assert!(check(&request, &sent, BEGIN).is_none());
}

#[test]
fn direct_collection_is_bound_to_one_destination_and_never_returns_a_path() {
    let direct = parse(
        "gent_secret_request",
        &json!({"request_id":ID,"purpose":PURPOSE,"recipient":PEER}),
    )
    .unwrap();
    let mut pending = status("pending");
    assert!(check(&direct, &pending, BEGIN).is_none());
    let peer = json!({"chat_id":PEER,"chat_name":"review","node_id":REMOTE,"node_name":"receiver","generation":1});
    pending["recipient"] = peer.clone();
    assert!(check(&request(), &pending, BEGIN).is_none());
    let offer = check(&direct, &pending, BEGIN).unwrap().offer.unwrap();
    assert_eq!(
        offer.recipient.unwrap(),
        format!("review on receiver ({PEER})")
    );
    for (field, value) in [
        ("chat_id", json!(CHAT)),
        ("generation", json!(0)),
        ("node_id", json!("bad")),
        ("node_id", json!(NODE)),
        ("chat_name", json!("\u{202e}evil")),
        ("node_name", json!("a\rb")),
        ("key", json!(UNTRUSTED)),
    ] {
        let mut malformed = pending.clone();
        malformed["recipient"][field] = value;
        assert!(check(&direct, &malformed, BEGIN).is_none(), "{field}");
    }
    pending["recipient"]["node_id"] = json!(NODE);
    pending["recipient"]["node_name"] = json!("workstation");
    assert!(check(&direct, &pending, BEGIN).unwrap().offer.is_some());
    let mut sent = status("sent");
    sent["recipient"] = peer;
    sent["message_id"] = json!(MESSAGE);
    let receipt = check(&direct, &sent, END + 1).unwrap();
    assert!(receipt.offer.is_none());
    assert_eq!(receipt.result["message_id"], MESSAGE);
    assert!(receipt.result.get("path").is_none());
    sent["path"] = json!(format!("{HOME}/secrets/{ID}"));
    assert!(check(&direct, &sent, BEGIN).is_none());
    sent["state"] = json!("installed");
    assert!(check(&direct, &sent, BEGIN).is_none());
}

#[test]
fn receiver_prepares_then_can_check_acceptance_after_expiry_without_offering_entry() {
    let prepare = parse(
        "gent_secret_prepare",
        &json!({"request_id":ID,"purpose":PURPOSE,"collector":PEER}),
    )
    .unwrap();
    let mut ready = json!({
        "state":"prepared","request_id":ID,"collector":PEER,"recipient":CHAT,
        "purpose":PURPOSE,"expires_at":END,"message_id":MESSAGE,"duplicate":true,
        "next_action":UNTRUSTED
    });
    let receipt = check(&prepare, &ready, BEGIN).unwrap();
    assert!(receipt.offer.is_none());
    assert_eq!(receipt.result["duplicate"], true);
    assert!(!receipt.result.to_string().contains(UNTRUSTED));
    assert!(check(&prepare, &ready, END).is_none());
    ready["purpose"] = json!("different");
    assert!(check(&prepare, &ready, BEGIN).is_none());
    let accept = parse("gent_secret_accept", &json!({"request_id":ID})).unwrap();
    let mut installed = json!({
        "state":"installed","request_id":ID,"collector":PEER,"message_id":MESSAGE,
        "acknowledged":false,"path":format!("{HOME}/secrets/{ID}"),"next_action":UNTRUSTED
    });
    let receipt = check(&accept, &installed, END + 1).unwrap();
    assert!(receipt.offer.is_none());
    assert_eq!(receipt.result["acknowledged"], false);
    assert!(!receipt.result.to_string().contains(UNTRUSTED));
    installed["collector"] = json!(CHAT);
    assert!(check(&accept, &installed, BEGIN).is_none());
}

#[test]
fn live_declines_survive_admission_pressure_and_expire() {
    let chat = crate::mcp::Chat::default();
    let first = request();
    assert!(first.admit(&chat, BEGIN).is_ok());
    first.decline(&chat);
    for i in 2..=64 {
        let mut other = request();
        other.request_id = format!("018bcfe5-6800-7000-8000-{i:012x}");
        assert!(other.admit(&chat, BEGIN).is_ok());
        assert!(other.first_attempt(&chat, BEGIN));
        assert!(!other.first_attempt(&chat, BEGIN));
    }
    let next = parse(
        "gent_secret_request",
        &json!({"request_id":"018bcfe5-6be8-7000-8000-000000000041","purpose":PURPOSE}),
    )
    .unwrap();
    assert!(matches!(
        next.admit(&chat, END - 1),
        Err(AdmissionError::Full)
    ));
    assert!(matches!(
        first.admit(&chat, END - 1),
        Err(AdmissionError::Declined)
    ));
    assert!(!first.first_attempt(&chat, END - 1));
    assert!(next.admit(&chat, END).is_ok());
    assert!(next.first_attempt(&chat, END));
    assert_eq!(chat.entry_attempts.lock().unwrap().len(), 1);
}
