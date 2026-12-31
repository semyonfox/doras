//! Shared types for interactive sessions. Command pipes never use screen frames.

use std::fmt;

use anyhow::{Context, Result, ensure};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeOwned, Error, SeqAccess, Visitor},
    ser::SerializeTuple,
};

use crate::{grid::Patch, wire::Id};

// changes with any of the messages below
pub const VERSION: u16 = 3;
pub const MAX_PLAIN: usize = 2 * 1024 * 1024;
pub const HISTORY_PAGE: usize = 24 * 1024;
pub const HISTORY_ROWS: usize = 256;
// rows the host keeps after they leave its screen
pub const MAX_LINES: usize = 4096;
pub const MAX_INPUT: usize = 4096;
pub const MAX_REFRESH: usize = 1100;
pub const MAX_FRAMES: usize = 10;
pub const MAX_IDLE: u32 = 7 * 86400;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Size {
    pub rows: u16,
    pub cols: u16,
}

const MAX_ROWS: u16 = 200;
const MAX_COLS: u16 = 500;
const MAX_CELLS: u16 = 40_000;

impl Size {
    // a larger window uses its top left corner
    pub fn fit(self) -> Self {
        let cols = self.cols.clamp(1, MAX_COLS);
        Self {
            rows: self.rows.clamp(1, MAX_ROWS.min(MAX_CELLS / cols)),
            cols,
        }
    }

    pub fn check(self) -> Result<Self> {
        ensure!(
            self.rows > 0 && self.cols > 0 && self == self.fit(),
            "terminal must fit within 200 rows, 500 columns and 40,000 cells"
        );
        Ok(self)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Launch {
    pub size: Size,
    pub args: Vec<Vec<u8>>,
    pub idle: u32,
}

impl Launch {
    pub fn check(&self) -> Result<()> {
        self.size.check()?;
        ensure!(
            (1..=MAX_IDLE).contains(&self.idle),
            "invalid detach timeout"
        );
        ensure!(
            self.args.len() <= 4096
                && self.args.first().is_none_or(|a| !a.is_empty())
                && self.args.iter().all(|a| !a.contains(&0)),
            "invalid terminal arguments"
        );
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Operation {
    Open(Launch),
    Attach { id: Option<Id>, size: Size },
    // rows from 'from' up to but not including 'to'
    History { id: Id, from: u64, to: u64 },
    List,
    Close(Id),
}

#[derive(Serialize, Deserialize)]
pub struct Info {
    pub id: Id,
    pub age: u64,
    pub viewers: u8,
}

/// Something typed. Both sides count keys and pictures instead of sending their
/// numbers, because the stream delivers each message once and in order.
#[derive(Serialize, Deserialize)]
pub struct Text {
    // pictures that arrived since the last message that said so
    pub seen: u64,
    pub data: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
pub enum Input {
    // one key, or text pasted at once
    Key(Text),
    // the same, already drawn here, so its echo can wait and share an update
    Drawn(Text),
    // one key for each letter. they can't be drawn here before the next prompt
    Letters(Text),
    DrawnLetters(Text),
    // a whole hidden line at once. neither its timing nor its length shows
    Hidden { text: Text, padding: Vec<u8> },
    Resize(Size),
    Take,
    // a receipt by itself, sent as soon as the last of its pictures arrived
    Ack(u64),
    Ping(u64),
    Detach,
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Failed(String),
    Sessions(Vec<Info>),
    Closed,
    Ready(Id),
    // tells this view's datagrams from those of others on the connection
    View {
        id: Id,
        number: u64,
    },
    Screen(Update),
    // the same, for a key the viewer could not draw by itself
    Answer(Update),
    // this key reached the program a while ago and nothing was drawn since
    Silent(u64),
    Page(Packed<Page>),
    // both end the view, with the number of terminal events the host filtered.
    // a program that animates its title adds to it all the time
    Detached(u64),
    Pong,
    Exit {
        code: i32,
        filtered: u64,
        last: Option<Update>,
    },
    // a standalone picture taken after 'through' and before the next ordered frame
    Refresh {
        through: u64,
        sample: u64,
        screen: Update,
    },
}

// no arbitrary terminal codes, OSC strings or queries from a remote program
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Meta {
    pub size: Size,
    pub row: u16,
    pub col: u16,
    pub alt: bool,
    pub hidden: bool,
    pub cursor_keys: bool,
    pub keypad: bool,
    pub paste: bool,
    pub mouse: u16,
    pub encoding: u16,
    pub shape: u8,
    pub control: bool,
    // the program reads single keys and draws its own echo
    pub raw: bool,
    // it reads a line and the kernel is told not to echo it
    pub secret: bool,
    pub editor: bool,
    // how many times a known shell has asked for a new line
    pub prompts: u64,
    pub epoch: u64,
    pub input: u64,
    pub lines: u64,
    pub bells: u64,
}

const PARTS: usize = 14;
// parts that count up. their growth is shorter than their value
const COUNTERS: [usize; 5] = [1, 3, 5, 6, 8];

impl Meta {
    pub fn check(&self) -> Result<()> {
        self.size.check()?;
        ensure!(
            self.row < self.size.rows
                && self.col < self.size.cols
                && matches!(self.mouse, 0 | 9 | 1000 | 1002 | 1003)
                && matches!(self.encoding, 0 | 1005 | 1006)
                && self.shape <= 6,
            "invalid terminal state"
        );
        Ok(())
    }

    // the first seven change most often, and their bits fit in one byte
    fn parts(&self, missed: u64) -> [u64; PARTS] {
        let modes = [
            self.raw,
            self.editor,
            self.paste,
            self.control,
            self.hidden,
            self.alt,
            self.cursor_keys,
            self.keypad,
            self.secret,
        ];
        [
            self.col.into(),
            self.input,
            self.row.into(),
            self.lines,
            missed,
            self.prompts,
            self.epoch,
            (0..).zip(modes).map(|(i, on)| u64::from(on) << i).sum(),
            self.bells,
            self.size.rows.into(),
            self.size.cols.into(),
            self.mouse.into(),
            self.encoding.into(),
            self.shape.into(),
        ]
    }

    fn from_parts(parts: [u64; PARTS]) -> Result<(Self, u64)> {
        let [
            col,
            input,
            row,
            lines,
            missed,
            prompts,
            epoch,
            modes,
            bells,
            rows,
            cols,
            mouse,
            encoding,
            shape,
        ] = parts;
        ensure!(modes >> 9 == 0, "invalid terminal state");
        let mode = |i: u32| modes >> i & 1 == 1;
        let meta = Self {
            size: Size {
                rows: rows.try_into()?,
                cols: cols.try_into()?,
            },
            row: row.try_into()?,
            col: col.try_into()?,
            raw: mode(0),
            editor: mode(1),
            paste: mode(2),
            control: mode(3),
            hidden: mode(4),
            alt: mode(5),
            cursor_keys: mode(6),
            keypad: mode(7),
            secret: mode(8),
            mouse: mouse.try_into()?,
            encoding: encoding.try_into()?,
            shape: shape.try_into()?,
            prompts,
            epoch,
            input,
            lines,
            bells,
        };
        meta.check()?;
        Ok((meta, missed))
    }
}

/// One step from the last ordered picture to the next.
#[derive(Serialize, Deserialize)]
pub struct Update {
    pub head: Head,
    pub changes: Packed<Patch>,
}

impl Update {
    pub fn size(&self) -> Result<usize> {
        Ok(postcard::experimental::serialized_size(self)?)
    }
}

/// The state around the picture, as far as it differs from the last update: a
/// bit for each changed part, then only those parts.
pub struct Head {
    changed: u16,
    values: Vec<u64>,
}

impl Head {
    /// `kept` counts the lines that scrolled off the top of the last picture.
    pub fn pack(meta: &Meta, previous: Option<&Meta>, kept: u64) -> Self {
        let missed = meta.lines - previous.map_or(0, |old| old.lines) - kept;
        let old = previous.map_or([0; PARTS], |old| old.parts(0));
        let mut head = Self {
            changed: 0,
            values: vec![],
        };
        for (i, (old, new)) in old.into_iter().zip(meta.parts(missed)).enumerate() {
            if new != old {
                head.changed |= 1 << i;
                // giving up control takes the input count back to zero
                let growth = new.wrapping_sub(old);
                let counts = COUNTERS.contains(&i);
                head.values.push(if counts { growth } else { new });
            }
        }
        head
    }

    /// Returns the new state and the number of lines that scrolled off the top
    /// of the last picture.
    pub fn unpack(self, previous: Option<&Meta>) -> Result<(Meta, u64)> {
        let mut parts = previous.map_or([0; PARTS], |old| old.parts(0));
        let changed = (0..PARTS).filter(|i| self.changed >> i & 1 == 1);
        for (i, value) in changed.zip(self.values) {
            parts[i] = if COUNTERS.contains(&i) {
                parts[i].wrapping_add(value)
            } else {
                value
            };
        }
        let (meta, missed) = Meta::from_parts(parts)?;
        let kept = meta
            .lines
            .checked_sub(previous.map_or(0, |old| old.lines))
            .and_then(|lines| lines.checked_sub(missed))
            .context("invalid terminal line count")?;
        Ok((meta, kept))
    }
}

impl Serialize for Head {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut tuple = serializer.serialize_tuple(1 + self.values.len())?;
        tuple.serialize_element(&self.changed)?;
        for value in &self.values {
            tuple.serialize_element(value)?;
        }
        tuple.end()
    }
}

impl<'de> Deserialize<'de> for Head {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Parts;
        impl<'de> Visitor<'de> for Parts {
            type Value = Head;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("terminal state")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Head, A::Error> {
                let mut next = || seq.next_element::<u64>()?.ok_or(A::Error::custom("short"));
                let changed = u16::try_from(next()?).map_err(A::Error::custom)?;
                if changed >> PARTS != 0 {
                    return Err(A::Error::custom("unknown terminal state"));
                }
                let values = (0..changed.count_ones()).map(|_| next());
                Ok(Head {
                    changed,
                    values: values.collect::<Result<_, _>>()?,
                })
            }
        }
        deserializer.deserialize_tuple(1 + PARTS, Parts)
    }
}

#[derive(Serialize, Deserialize)]
pub struct Page {
    pub start: u64,
    pub lines: Vec<String>,
}

// each patch is independent. never share a compression dictionary with login,
// keyboard input, or another terminal.
#[derive(Serialize, Deserialize)]
pub enum Packed<T> {
    Plain(T),
    Deflate(Vec<u8>),
}

impl<T: Serialize + DeserializeOwned> Packed<T> {
    pub fn encode(value: T) -> Result<Self> {
        let bytes = postcard::to_stdvec(&value)?;
        ensure!(bytes.len() <= MAX_PLAIN, "terminal update too large");
        if bytes.len() > 40 {
            let compressed = miniz_oxide::deflate::compress_to_vec(&bytes, 6);
            if compressed.len() + 2 < bytes.len() {
                return Ok(Self::Deflate(compressed));
            }
        }
        Ok(Self::Plain(value))
    }

    pub fn unpack(self, max: usize) -> Result<T> {
        let bytes = match self {
            Self::Plain(value) => return Ok(value),
            Self::Deflate(v) => miniz_oxide::inflate::decompress_to_vec_with_limit(&v, max)
                .map_err(|_| anyhow::anyhow!("invalid compressed terminal update"))?,
        };
        let (value, rest) = postcard::take_from_bytes(&bytes)?;
        ensure!(rest.is_empty(), "unexpected bytes after terminal update");
        Ok(value)
    }
}
