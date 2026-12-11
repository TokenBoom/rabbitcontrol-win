use super::*;

#[test]
fn parse_send_sas_reply_handles_triggered_throttled_and_errors() {
    assert_eq!(
        parse_send_sas_reply(r#"{"ok":true,"triggered":true}"#),
        Ok(true)
    );
    assert_eq!(
        parse_send_sas_reply(r#"{"ok":true,"triggered":false}"#),
        Ok(false)
    );
    assert_eq!(parse_send_sas_reply(r#"{"ok":true}"#), Ok(true));
    assert_eq!(
        parse_send_sas_reply(r#"{"ok":false,"error":"unauthorized"}"#),
        Err("unauthorized".to_string())
    );
    assert!(parse_send_sas_reply("not-json").is_err());
}
