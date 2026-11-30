//! Output messages: property writes and preset list changes (report 3).
//!
//! The host speaks the same JUCE `ValueTreeSynchroniser` format the board
//! uses for its notifications (see [`crate::decode_change`]). The frames
//! below are exactly those the official RØDECaster app was seen sending on
//! firmware 1.7.6 (capture of 2026-11-30): set a property, add a child, remove
//! a child. Nothing else can be built here.
//!
//! On the wire: report 3, the message length (u32, little-endian), then the
//! message. A message longer than one report continues in the next reports,
//! each one report ID followed by the next raw bytes, zero padded.
//!
//! This module only encodes. Choosing *what* may be written (an object that
//! exists in the current state, a known property, a value in range) is the
//! caller's job: see D-017.

use crate::tree::{Node, Var, encode_tree, write_int, write_var};
use crate::{PROPERTY_OUT_REPORT_ID, PROPERTY_REPORT_DATA_LEN};

/// Change types the host sends (a subset of `ValueTreeSynchroniser`).
const SET_PROPERTY: u8 = 1;
const ADD_CHILD: u8 = 3;
const REMOVE_CHILD: u8 = 4;

/// Longest message accepted. The longest one seen from the app is a preset
/// (about 320 bytes); this leaves ample room while keeping a typo from
/// flooding the board.
pub const MAX_MESSAGE_LEN: usize = 4096;

/// A full output report, as written to `hidraw`.
pub type Report = [u8; 1 + PROPERTY_REPORT_DATA_LEN];

/// A value the host may write: only the types seen in the app's writes.
#[derive(Debug, Clone, PartialEq)]
pub enum WriteValue {
    /// Marker `1`, e.g. `channelCurrentFxPreset`, `fxPresetIdx`.
    Int(i32),
    /// Markers `2` / `3`, e.g. `hpfOn`.
    Bool(bool),
    /// Marker `4`, e.g. `eqHighGain`.
    Double(f64),
    /// Marker `5`, e.g. `fxPresetContents`.
    String(String),
}

impl From<WriteValue> for Var {
    fn from(value: WriteValue) -> Self {
        match value {
            WriteValue::Int(value) => Self::Int(value),
            WriteValue::Bool(value) => Self::Bool(value),
            WriteValue::Double(value) => Self::Double(value),
            WriteValue::String(value) => Self::String(value),
        }
    }
}

/// One message to the board.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    /// Set property `name` of the node at `path` (child indices from the root).
    SetProperty {
        /// Child index at each level, from the root.
        path: Vec<usize>,
        /// Property name.
        name: String,
        /// New value.
        value: WriteValue,
    },
    /// Add an empty node of type `kind` as child `index` of the node at
    /// `parent` (the app adds an empty `FXPRESET`, then sets its properties).
    AddEmptyChild {
        /// Path of the parent.
        parent: Vec<usize>,
        /// Position of the new child.
        index: usize,
        /// Node type, e.g. `FXPRESET`.
        kind: String,
    },
    /// Remove child `index` of the node at `parent`. Later children shift
    /// down by one: any path kept from before is out of date.
    RemoveChild {
        /// Path of the parent.
        parent: Vec<usize>,
        /// Position of the child to remove.
        index: usize,
    },
}

/// Why a message could not be encoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EncodeError {
    /// A name contains a NUL byte, which would cut it short on the wire.
    #[error("name or text contains a NUL byte")]
    Nul,
    /// The message is longer than [`MAX_MESSAGE_LEN`].
    #[error("message of {0} bytes is too long")]
    TooLong(usize),
    /// A count does not fit the 4 bytes JUCE writes.
    #[error("index {0} is out of range")]
    Index(usize),
}

fn push_count(out: &mut Vec<u8>, value: usize) -> Result<(), EncodeError> {
    let value = u32::try_from(value)
        .ok()
        .filter(|value| *value <= 0x7FFF_FFFF)
        .ok_or(EncodeError::Index(value))?;
    write_int(out, i64::from(value));
    Ok(())
}

fn push_path(out: &mut Vec<u8>, path: &[usize]) -> Result<(), EncodeError> {
    push_count(out, path.len())?;
    for index in path {
        push_count(out, *index)?;
    }
    Ok(())
}

fn push_name(out: &mut Vec<u8>, name: &str) -> Result<(), EncodeError> {
    if name.contains('\0') {
        return Err(EncodeError::Nul);
    }
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    Ok(())
}

/// Encodes one message (without the length prefix).
///
/// # Errors
///
/// Returns [`EncodeError`] if a name contains NUL, an index is out of range,
/// or the message is longer than [`MAX_MESSAGE_LEN`].
pub fn encode_message(message: &Message) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::new();
    match message {
        Message::SetProperty { path, name, value } => {
            out.push(SET_PROPERTY);
            push_path(&mut out, path)?;
            push_name(&mut out, name)?;
            if let WriteValue::String(text) = value
                && text.contains('\0')
            {
                return Err(EncodeError::Nul);
            }
            write_var(&mut out, &Var::from(value.clone()));
        }
        Message::AddEmptyChild {
            parent,
            index,
            kind,
        } => {
            out.push(ADD_CHILD);
            push_path(&mut out, parent)?;
            push_count(&mut out, *index)?;
            if kind.contains('\0') {
                return Err(EncodeError::Nul);
            }
            out.extend(encode_tree(&Node {
                name: kind.clone(),
                ..Node::default()
            }));
        }
        Message::RemoveChild { parent, index } => {
            out.push(REMOVE_CHILD);
            push_path(&mut out, parent)?;
            push_count(&mut out, *index)?;
        }
    }
    if out.len() > MAX_MESSAGE_LEN {
        return Err(EncodeError::TooLong(out.len()));
    }
    Ok(out)
}

/// The reports that carry one message, in order.
///
/// # Errors
///
/// As [`encode_message`].
pub fn message_reports(message: &Message) -> Result<Vec<Report>, EncodeError> {
    let body = encode_message(message)?;
    let len = u32::try_from(body.len()).map_err(|_| EncodeError::TooLong(body.len()))?;
    let mut stream = len.to_le_bytes().to_vec();
    stream.extend(body);
    Ok(stream
        .chunks(PROPERTY_REPORT_DATA_LEN)
        .map(|chunk| {
            let mut report = [0; 1 + PROPERTY_REPORT_DATA_LEN];
            report[0] = PROPERTY_OUT_REPORT_ID;
            for (slot, byte) in report.iter_mut().skip(1).zip(chunk) {
                *slot = *byte;
            }
            report
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{
        EncodeError, MAX_MESSAGE_LEN, Message, WriteValue, encode_message, message_reports,
    };
    use crate::{Change, Var, decode_change};

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    }

    /// The single report carrying `message`, checked against the bytes the
    /// official app sent (trailing zero padding left out of `expected`).
    fn assert_one_report(message: &Message, expected: &str) {
        let reports = message_reports(message).unwrap();
        assert_eq!(reports.len(), 1);
        let expected = hex(expected);
        assert_eq!(reports[0][..expected.len()], expected[..]);
        assert!(reports[0][expected.len()..].iter().all(|byte| *byte == 0));
    }

    fn set(path: &[usize], name: &str, value: WriteValue) -> Message {
        Message::SetProperty {
            path: path.to_vec(),
            name: name.to_owned(),
            value,
        }
    }

    #[test]
    fn a_double_matches_the_app() {
        // EQ High Gain of Mic 1 (node 26) set to 0.79 (+7.0 dB).
        assert_one_report(
            &set(&[26], "eqHighGain", WriteValue::Double(f64::from(0.79_f32))),
            "031b000000010101011a6571486967684761696e0001090400000020ae47e93f",
        );
    }

    #[test]
    fn a_boolean_matches_the_app() {
        // HPF of Mic 1 switched off: false is marker 3.
        assert_one_report(
            &set(&[26], "hpfOn", WriteValue::Bool(false)),
            "030e000000010101011a6870664f6e00010103",
        );
    }

    #[test]
    fn a_negative_int_matches_the_app() {
        // Mic 1 left without a preset before one is deleted.
        assert_one_report(
            &set(&[26], "channelCurrentFxPreset", WriteValue::Int(-1)),
            "0323000000010101011a6368616e6e656c43757272656e74467850726573657400010501ffffffff",
        );
    }

    #[test]
    fn adding_an_empty_preset_matches_the_app() {
        assert_one_report(
            &Message::AddEmptyChild {
                parent: vec![256],
                index: 5,
                kind: "FXPRESET".to_owned(),
            },
            "031300000003010102000101054658505245534554000000",
        );
    }

    #[test]
    fn removing_a_preset_matches_the_app() {
        assert_one_report(
            &Message::RemoveChild {
                parent: vec![256],
                index: 5,
            },
            "03080000000401010200010105",
        );
    }

    #[test]
    fn a_long_string_continues_in_a_second_report_like_the_app() {
        let contents = "Custom|0.75|0.8|0.7|0.75|0.8|0.7|1|0|0.81|0.72|0.35|0.67|1|0.41|0.7|\
0.42|0.39|0.83|1|0.76|0.52|0.47|0.42|0.39|0|1|0.25|0.62|0.38|0.38|0.300001|0.2|1|1|0.85|\
0.020202|0.58|1|0.67|0.040404|0.62|1|0.71|0.020202|0.79|1|0.67|0.333333|1|0.5|0|1";
        let reports = message_reports(&set(
            &[256, 5],
            "fxPresetContents",
            WriteValue::String(contents.to_owned()),
        ))
        .unwrap();
        assert_eq!(reports.len(), 2);
        // The whole first report as sent by the app: length 266, path /256/5,
        // string size 0x1ef, then the text up to the 256th byte.
        assert_eq!(
            reports[0][..],
            hex(concat!(
                "030a01000001010202000101056678507265736574436f6e74656e74730001ef05437573746f6d7c302e37357c302e38",
                "7c302e377c302e37357c302e387c302e377c317c307c302e38317c302e37327c302e33357c302e36377c317c302e3431",
                "7c302e377c302e34327c302e33397c302e38337c317c302e37367c302e35327c302e34377c302e34327c302e33397c30",
                "7c317c302e32357c302e36327c302e33387c302e33387c302e3330303030317c302e327c317c317c302e38357c302e30",
                "32303230327c302e35387c317c302e36377c302e3034303430347c302e36327c317c302e37317c302e3032303230327c",
                "302e37397c317c302e36377c302e3333",
            ))[..]
        );
        assert_eq!(
            reports[1][..16],
            hex("03333333337c317c302e357c307c3100")[..]
        );
        assert!(reports[1][16..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn the_board_decodes_what_we_encode() {
        // Same format both ways: our decoder reads our messages back.
        let message = set(&[256, 4], "fxPresetIdx", WriteValue::Int(6));
        assert_eq!(
            decode_change(&encode_message(&message).unwrap()),
            Ok(Change::PropertyChanged {
                path: vec![256, 4],
                name: "fxPresetIdx".to_owned(),
                value: Var::Int(6),
            })
        );
    }

    #[test]
    fn every_report_is_a_property_report() {
        // Hardware safety: nothing here can reach report 1 (mode commands).
        let long = set(&[1], "x", WriteValue::String("a".repeat(1000)));
        for report in message_reports(&long).unwrap() {
            assert_eq!(report[0], crate::PROPERTY_OUT_REPORT_ID);
        }
    }

    #[test]
    fn refuses_what_would_corrupt_the_message() {
        assert_eq!(
            encode_message(&set(&[26], "eq\0On", WriteValue::Bool(true))),
            Err(EncodeError::Nul)
        );
        assert_eq!(
            encode_message(&set(&[26], "x", WriteValue::String("a\0b".to_owned()))),
            Err(EncodeError::Nul)
        );
        assert_eq!(
            encode_message(&Message::AddEmptyChild {
                parent: vec![256],
                index: 0,
                kind: "FX\0".to_owned(),
            }),
            Err(EncodeError::Nul)
        );
        assert!(matches!(
            encode_message(&set(
                &[1],
                "x",
                WriteValue::String("a".repeat(MAX_MESSAGE_LEN))
            )),
            Err(EncodeError::TooLong(_))
        ));
        assert_eq!(
            encode_message(&Message::RemoveChild {
                parent: vec![usize::MAX],
                index: 0,
            }),
            Err(EncodeError::Index(usize::MAX))
        );
    }
}
