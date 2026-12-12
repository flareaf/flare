//! Argument parsing for ids and text that begin with '-' (ARCHITECTURE.md
//! C4; docs/guidelines/text.md T1).

use super::*;

#[test]
fn a_valid_dash_prefixed_room_id_is_an_operand() {
    let id = "-XGiYFzxjGDv5x4DD2ozKw";
    let group = Cli::try_parse_from(["flare", "--json", "group", "members", id]);
    assert!(
        matches!(group, Ok(Cli { json: true, command: Command::Device(DeviceCommand::Group {
        command: GroupCommand::Members { group },
    }), .. }) if group == id)
    );
    let direct = Cli::try_parse_from(["flare", "send", id, "Hello"]);
    assert!(
        matches!(direct, Ok(Cli { command: Command::Device(DeviceCommand::Send { chat, text }), .. })
        if chat == id && text == "Hello")
    );
}

#[test]
fn a_dash_prefixed_contact_id_is_a_contact() {
    let parsed = Cli::try_parse_from([
        "flare",
        "group",
        "create",
        "Launch",
        "-WEBh2ELfiQd7ncKPgyhlg",
        "Ben",
    ]);
    assert!(
        matches!(parsed, Ok(Cli { command: Command::Device(DeviceCommand::Group {
        command: GroupCommand::Create { name, contacts, sensitive: false },
    }), .. }) if name == "Launch" && contacts == ["-WEBh2ELfiQd7ncKPgyhlg", "Ben"])
    );
}

#[test]
fn sensitive_goes_before_the_name() {
    let parsed = Cli::try_parse_from(["flare", "group", "create", "--sensitive", "Launch", "Ben"]);
    assert!(
        matches!(parsed, Ok(Cli { command: Command::Device(DeviceCommand::Group {
        command: GroupCommand::Create { name, contacts, sensitive: true },
    }), .. }) if name == "Launch" && contacts == ["Ben"])
    );
}

#[test]
fn message_text_may_begin_with_a_dash() {
    let parsed = Cli::try_parse_from(["flare", "send", "chat-id", "-1"]);
    assert!(
        matches!(parsed, Ok(Cli { command: Command::Device(DeviceCommand::Send { chat, text }), .. })
        if chat == "chat-id" && text == "-1")
    );
}

#[test]
fn devices_refuse_agent() {
    for args in [
        &["flare", "devices", "list"][..],
        &["flare", "devices", "approve", "-"],
        &["flare", "devices", "remove", "d@eu1"],
        &["flare", "devices", "send-history", "d@eu1"],
        &["flare", "devices", "history"],
    ] {
        let parsed = Cli::try_parse_from(args);
        assert!(
            matches!(parsed, Ok(Cli { command: Command::Device(command), .. })
            if !command.agent_inspection())
        );
    }
}
