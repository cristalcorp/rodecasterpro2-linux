//! `rcp2ctl set`: change one processing setting of a channel strip, through
//! the board service (table W of `05-Etats-et-flux` § 7 bis).
//!
//! This side turns what the user typed into a raw value (W5) and finds the
//! strip in the state the service serves; everything else (whether the board
//! may be written now, whether the setting exists on that strip, whether the
//! board took the value) is the service's to say.

use std::io::Write;

use rcp2_proto::{Kind, SETTINGS, Setting, WriteValue, on_wire};

use crate::CliError;
use crate::daemon::{self, ChannelDto, StateDto, Value, WriteOutcome, WriteRequest};

/// What the user typed.
pub(crate) struct SetArgs<'a> {
    pub(crate) channel: &'a str,
    pub(crate) setting: &'a str,
    pub(crate) value: &'a str,
    pub(crate) raw: bool,
    pub(crate) dry_run: bool,
}

/// Runs `rcp2ctl set`.
pub(crate) fn set(args: &SetArgs<'_>, out: &mut impl Write) -> Result<(), CliError> {
    let setting = find_setting(args.setting)?;
    let value = parse_value(setting, args.value, args.raw)?;
    let state = crate::query_board(daemon::Request::State)?;
    let strip = find_strip(&state, args.channel)?;
    let request = WriteRequest {
        dry_run: args.dry_run,
        index: strip.index,
        source: strip.code.unwrap_or(-1),
        property: setting.property.to_owned(),
        value,
    };
    let outcome = daemon::write(&request)?;
    report(args.channel, strip, setting, &request, &outcome, out)
}

/// The setting named `name`, its case ignored.
fn find_setting(name: &str) -> Result<&'static Setting, CliError> {
    SETTINGS
        .iter()
        .find(|setting| setting.property.eq_ignore_ascii_case(name))
        .ok_or_else(|| {
            let names: Vec<_> = SETTINGS.iter().map(|setting| setting.property).collect();
            CliError::UnknownSetting(name.to_owned(), names.join(", "))
        })
}

/// W4, W5: the raw value to send for what the user typed.
fn parse_value(setting: &Setting, text: &str, raw: bool) -> Result<WriteValue, CliError> {
    let bad = |why: String| CliError::BadValue(format!("{}: {why}", setting.property));
    match setting.kind {
        Kind::Switch => match text.to_ascii_lowercase().as_str() {
            "true" | "on" => Ok(WriteValue::Bool(true)),
            "false" | "off" => Ok(WriteValue::Bool(false)),
            _ => Err(bad("a switch takes true or false".to_owned())),
        },
        Kind::Level(scale) => {
            let number: f64 = text
                .parse()
                .ok()
                .filter(|number: &f64| number.is_finite())
                .ok_or_else(|| bad(format!("`{text}` is not a number")))?;
            let raw_value = if raw {
                if !(0.0..=1.0).contains(&number) {
                    return Err(bad("a raw value is from 0 to 1".to_owned()));
                }
                number
            } else {
                scale.to_raw(number).map_err(|err| bad(err.to_string()))?
            };
            Ok(WriteValue::Double(on_wire(raw_value)))
        }
    }
}

/// Lowercase, without spaces or separators: `Mic 1` and `mic1` are the same.
fn normalise(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The strip the user named, by source (`mic1`) or by tree index (`0x01a`,
/// `26`), in the state the service serves.
fn find_strip<'a>(state: &'a StateDto, name: &str) -> Result<&'a ChannelDto, CliError> {
    if !state.connected {
        return Err(CliError::BoardNotReady(
            crate::BOARD_NOT_CONNECTED.to_owned(),
        ));
    }
    if state.channels.is_empty() {
        let why = if state.subscribed {
            format!("{} Try again in a moment.", crate::BOARD_BEING_READ)
        } else {
            "Board connected, not followed: run `rcp2ctl board` first.".to_owned()
        };
        return Err(CliError::BoardNotReady(why));
    }
    let index = name.strip_prefix("0x").map_or_else(
        || name.parse().ok(),
        |hex| usize::from_str_radix(hex, 16).ok(),
    );
    let matches: Vec<&ChannelDto> = state
        .channels
        .iter()
        .filter(|channel| match index {
            Some(index) => channel.index == index,
            None => normalise(&channel.source) == normalise(name),
        })
        .collect();
    let listed = || {
        state
            .channels
            .iter()
            .filter(|channel| channel.code.is_some_and(|code| code >= 0))
            .map(|channel| format!("{} (0x{:03x})", normalise(&channel.source), channel.index))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match matches.as_slice() {
        [strip] if strip.code.is_some_and(|code| code >= 0) => Ok(strip),
        [_] => Err(CliError::NoStrip(format!(
            "the strip `{name}` has no source; strips: {}",
            listed()
        ))),
        [] => Err(CliError::NoStrip(format!(
            "no strip `{name}`; strips: {}",
            listed()
        ))),
        _ => Err(CliError::NoStrip(format!(
            "several strips are `{name}`: name one by its index; strips: {}",
            listed()
        ))),
    }
}

/// A raw level as text: up to six decimals, without trailing zeros.
fn raw_text(raw: f64) -> String {
    let text = format!("{raw:.6}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// A value as the screen shows it, with the raw value.
fn shown(setting: &Setting, value: &Value) -> String {
    match (setting.kind, value) {
        (Kind::Level(scale), Value::Number(raw)) => match scale.to_unit(*raw) {
            Some(unit) => format!("{} (raw {})", scale.format(unit), raw_text(*raw)),
            None => format!("raw {}", raw_text(*raw)),
        },
        (_, Value::Bool(value)) => value.to_string(),
        (_, Value::Number(raw)) => raw_text(*raw),
        (_, Value::Text(text)) => text.clone(),
    }
}

/// The command that puts the value back.
fn undo(channel: &str, setting: &Setting, before: &Value) -> String {
    match before {
        Value::Bool(value) => format!("rcp2ctl set {channel} {} {value}", setting.property),
        Value::Number(raw) => format!("rcp2ctl set {channel} {} --raw {raw}", setting.property),
        Value::Text(text) => format!("(value {text}: not one `set` writes)"),
    }
}

/// W6 to W9: what the user is told.
fn report(
    channel: &str,
    strip: &ChannelDto,
    setting: &Setting,
    request: &WriteRequest,
    outcome: &WriteOutcome,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let what = format!(
        "{} (0x{:03x}) {}",
        strip.source, strip.index, setting.property
    );
    let new = match &request.value {
        WriteValue::Bool(value) => Value::Bool(*value),
        WriteValue::Double(value) => Value::Number(*value),
        WriteValue::Int(value) => Value::Number(f64::from(*value)),
        WriteValue::String(value) => Value::Text(value.clone()),
    };
    match outcome {
        WriteOutcome::Refused { reason } => Err(CliError::WriteRefused(reason.clone())),
        WriteOutcome::Planned { before, reports } => {
            writeln!(
                out,
                "{what}: {} → {}",
                shown(setting, before),
                shown(setting, &new)
            )?;
            writeln!(out, "Would send (report ID first, padding left out):")?;
            for report in reports {
                writeln!(out, "  {report}")?;
            }
            writeln!(out, "Nothing sent (--dry-run).")?;
            Ok(())
        }
        WriteOutcome::Verified { before, after } => {
            writeln!(
                out,
                "{what}: {} → {}, read back from the board.",
                shown(setting, before),
                shown(setting, after)
            )?;
            Ok(())
        }
        WriteOutcome::NotTaken { before, after } => {
            let holds = after.as_ref().map_or_else(
                || "no such setting any more".to_owned(),
                |after| shown(setting, after),
            );
            writeln!(
                out,
                "{what}: sent {}, but the board did not take it: it holds {holds} (before: {}).",
                shown(setting, &new),
                shown(setting, before)
            )?;
            Err(CliError::WriteNotConfirmed)
        }
        WriteOutcome::Unverified { before, reason } => {
            writeln!(
                out,
                "{what}: sent {}, not verified: {reason}.\nBefore: {}. To go back: {}",
                shown(setting, &new),
                shown(setting, before),
                undo(channel, setting, before)
            )?;
            Err(CliError::WriteNotConfirmed)
        }
        WriteOutcome::Interrupted { before, reason } => {
            writeln!(
                out,
                "{what}: write interrupted: {reason}.\nBefore: {}. To go back: {}",
                shown(setting, before),
                undo(channel, setting, before)
            )?;
            Err(CliError::WriteNotConfirmed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{find_setting, find_strip, parse_value, report, shown};
    use crate::CliError;
    use crate::daemon::{
        ChannelDto, PROTOCOL_VERSION, StateDto, Value, WriteOutcome, WriteRequest,
    };
    use rcp2_proto::{WriteValue, on_wire};

    fn strip(index: usize, source: &str, code: i32) -> ChannelDto {
        ChannelDto {
            index,
            source: source.to_owned(),
            code: Some(code),
            muted: Some(false),
            level: None,
        }
    }

    fn state(channels: Vec<ChannelDto>) -> StateDto {
        StateDto {
            version: PROTOCOL_VERSION,
            connected: true,
            state_known: true,
            refreshing: false,
            starting: false,
            subscribed: true,
            firmware: None,
            channels,
            fader_count: 0,
            notifications: 0,
        }
    }

    fn board() -> StateDto {
        state(vec![
            strip(26, "Mic 1", 0),
            strip(27, "USB 1", 7),
            strip(28, "SMART Pads", 11),
            strip(29, "(empty)", -1),
        ])
    }

    #[test]
    fn a_strip_is_named_by_its_source_or_its_index() {
        let board = board();
        assert_eq!(find_strip(&board, "mic1").unwrap().index, 26);
        assert_eq!(find_strip(&board, "Mic 1").unwrap().index, 26);
        assert_eq!(find_strip(&board, "smart-pads").unwrap().index, 28);
        assert_eq!(find_strip(&board, "0x01b").unwrap().index, 27);
        assert_eq!(find_strip(&board, "27").unwrap().index, 27);
        for missing in ["mic2", "0x01d", "99"] {
            assert!(matches!(
                find_strip(&board, missing),
                Err(CliError::NoStrip(_))
            ));
        }
        let twice = state(vec![strip(26, "Mic 1", 0), strip(30, "Mic 1", 0)]);
        assert!(matches!(
            find_strip(&twice, "mic1"),
            Err(CliError::NoStrip(_))
        ));
    }

    #[test]
    fn w1_without_strips_the_service_s_word_is_given() {
        let absent = StateDto {
            connected: false,
            ..state(vec![])
        };
        assert!(matches!(
            find_strip(&absent, "mic1"),
            Err(CliError::BoardNotReady(why)) if why == crate::BOARD_NOT_CONNECTED
        ));
        let unfollowed = StateDto {
            subscribed: false,
            ..state(vec![])
        };
        assert!(matches!(
            find_strip(&unfollowed, "mic1"),
            Err(CliError::BoardNotReady(why)) if why.contains("rcp2ctl board")
        ));
        assert!(matches!(
            find_strip(&state(vec![]), "mic1"),
            Err(CliError::BoardNotReady(why)) if why.contains(crate::BOARD_BEING_READ)
        ));
    }

    #[test]
    fn w5_values_are_read_in_the_screen_s_unit_or_raw() {
        let gain = find_setting("eqhighgain").unwrap();
        assert_eq!(
            parse_value(gain, "6.7", false).unwrap(),
            WriteValue::Double(on_wire(0.78))
        );
        assert_eq!(
            parse_value(gain, "0.78", true).unwrap(),
            WriteValue::Double(on_wire(0.78))
        );
        for (text, raw) in [("13", false), ("1.5", true), ("loud", false), ("inf", true)] {
            assert!(matches!(
                parse_value(gain, text, raw),
                Err(CliError::BadValue(_))
            ));
        }
        let punch = find_setting("channelPunch").unwrap();
        assert!(matches!(
            parse_value(punch, "0.5", false),
            Err(CliError::BadValue(_))
        ));
        assert!(parse_value(punch, "0.5", true).is_ok());
        let hpf = find_setting("hpfOn").unwrap();
        assert_eq!(
            parse_value(hpf, "off", false).unwrap(),
            WriteValue::Bool(false)
        );
        assert!(matches!(
            parse_value(hpf, "1", false),
            Err(CliError::BadValue(_))
        ));
        assert!(matches!(
            find_setting("inputMicrophoneGain"),
            Err(CliError::UnknownSetting(..))
        ));
    }

    fn told(value: WriteValue, outcome: &WriteOutcome) -> (String, Result<(), CliError>) {
        let board = board();
        let request = WriteRequest {
            dry_run: false,
            index: 26,
            source: 0,
            property: "eqHighGain".to_owned(),
            value,
        };
        let setting = find_setting("eqHighGain").unwrap();
        let mut out = Vec::new();
        let result = report(
            "mic1",
            &board.channels[0],
            setting,
            &request,
            outcome,
            &mut out,
        );
        (String::from_utf8(out).unwrap(), result)
    }

    #[test]
    fn w6_w9_only_a_value_read_back_is_reported_done() {
        let before = Value::Number(0.79);
        let value = WriteValue::Double(on_wire(0.78));
        let (text, result) = told(
            value.clone(),
            &WriteOutcome::Verified {
                before: before.clone(),
                after: Value::Number(0.780_001),
            },
        );
        assert!(result.is_ok());
        assert_eq!(
            text,
            "Mic 1 (0x01a) eqHighGain: 7.0 dB (raw 0.79) → 6.7 dB (raw 0.780001), read back from the board.\n"
        );
        let (text, result) = told(
            value.clone(),
            &WriteOutcome::NotTaken {
                before: before.clone(),
                after: Some(before.clone()),
            },
        );
        assert!(matches!(result, Err(CliError::WriteNotConfirmed)));
        assert!(text.contains("did not take it: it holds 7.0 dB"));
        let (text, result) = told(
            value.clone(),
            &WriteOutcome::Unverified {
                before: before.clone(),
                reason: "late".to_owned(),
            },
        );
        assert!(matches!(result, Err(CliError::WriteNotConfirmed)));
        assert!(text.contains("not verified: late"));
        assert!(text.contains("To go back: rcp2ctl set mic1 eqHighGain --raw 0.79"));
        let (text, result) = told(
            value.clone(),
            &WriteOutcome::Interrupted {
                before,
                reason: "unplugged".to_owned(),
            },
        );
        assert!(matches!(result, Err(CliError::WriteNotConfirmed)));
        assert!(text.contains("interrupted: unplugged"));
        assert!(text.contains("--raw 0.79"));
        let (_, result) = told(
            value,
            &WriteOutcome::Refused {
                reason: "busy".to_owned(),
            },
        );
        assert!(matches!(result, Err(CliError::WriteRefused(reason)) if reason == "busy"));
    }

    #[test]
    fn a_dry_run_shows_the_report_and_sends_nothing() {
        let (text, result) = told(
            WriteValue::Double(on_wire(0.78)),
            &WriteOutcome::Planned {
                before: Value::Number(0.79),
                reports: vec!["03 1b 00".to_owned()],
            },
        );
        assert!(result.is_ok());
        assert!(text.contains("7.0 dB (raw 0.79) → 6.7 dB (raw 0.78)"));
        assert!(text.contains("  03 1b 00\n"));
        assert!(text.ends_with("Nothing sent (--dry-run).\n"));
    }

    #[test]
    fn switches_show_their_property_s_value() {
        let hpf = find_setting("hpfOn").unwrap();
        assert_eq!(shown(hpf, &Value::Bool(true)), "true");
    }
}
