//! Secrets read from files: every [`Secret`] setting `<key>` may instead be given as
//! `<key>_file = "/path"`, the path of a file holding it (a systemd credential under
//! `$CREDENTIALS_DIRECTORY`, a Kubernetes or Docker secret).
//!
//! [`Files`] is a deserializer over a configuration [`Value`] that does it for every section and
//! every plugin: in a table deserialised as a struct, a key `<key>_file` the struct lacks, beside a
//! field `<key>` it has, becomes `<key>`, read from the file; in a map (such as `fetch.headers`) any
//! `<key>_file` given a string does. The file is read when the configuration is loaded, at startup
//! and on every reload: one trailing newline is trimmed, and a file other users may read or write
//! is refused. Only a [`Secret`] takes a value from a file; anything else read so is an error.

use std::path::Path;

use cachedaddy_api::Secret;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use toml::{Table, Value};

/// The suffix of a key naming the file a secret is read from.
const SUFFIX: &str = "_file";

/// A configuration value to deserialise, with `<key>_file` keys read into their secrets.
#[derive(Debug)]
pub(crate) struct Files<'a> {
    value: Value,
    /// Every file read, with what it held, for the reload's comparison of restart-only sections.
    read: &'a mut Vec<(String, Secret)>,
}

impl<'a> Files<'a> {
    pub(crate) fn new(value: Value, read: &'a mut Vec<(String, Secret)>) -> Self {
        Self { value, read }
    }
}

fn error(message: impl std::fmt::Display) -> toml::de::Error {
    de::Error::custom(message)
}

/// Reads the secret in `path`, refusing a file other users may read or write.
fn read(key: &str, path: &str) -> Result<String, String> {
    let file = Path::new(path);
    if !file.is_absolute() {
        return Err(format!("{key}: {path:?} is not an absolute path"));
    }
    let metadata =
        std::fs::metadata(file).map_err(|error| format!("{key}: cannot read {path}: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = metadata.permissions().mode() & 0o7777;
        if mode & 0o006 != 0 {
            return Err(format!(
                "{key}: {path} is {} by other users (mode {mode:04o}); make it readable by the \
                 server's user or group alone, such as 0400 or 0440",
                if mode & 0o004 != 0 {
                    "readable"
                } else {
                    "writable"
                }
            ));
        }
    }
    if !metadata.is_file() {
        return Err(format!("{key}: {path} is not a file"));
    }
    let text = std::fs::read_to_string(file)
        .map_err(|error| format!("{key}: cannot read {path}: {error}"))?;
    let text = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(&text);
    if text.is_empty() {
        return Err(format!("{key}: {path} is empty"));
    }
    Ok(text.to_owned())
}

/// One entry of a table as it is deserialised.
enum Item {
    Value(Value),
    /// `<key>_file`: the key as written and the path.
    File(String, String),
}

/// The entries of `table`, with each `<key>_file` that names a secret's file turned into `<key>`:
/// for a struct, those whose `<key>` is one of `fields` (and `<key>_file` is not); for a map
/// (`fields` `None`), those given a string.
fn entries(table: Table, fields: Option<&[&str]>) -> Result<Vec<(String, Item)>, toml::de::Error> {
    let mut entries = Vec::with_capacity(table.len());
    let mut renamed = Vec::new();
    for (key, value) in table {
        let base = key.strip_suffix(SUFFIX).filter(|base| !base.is_empty());
        let file = match (base, fields) {
            (Some(base), Some(fields)) => !fields.contains(&key.as_str()) && fields.contains(&base),
            (Some(_), None) => value.is_str(),
            (None, _) => false,
        };
        let Some(base) = base.filter(|_| file) else {
            entries.push((key, Item::Value(value)));
            continue;
        };
        let Value::String(path) = value else {
            return Err(error(format!(
                "{key}: expected the path of the file that holds `{base}`"
            )));
        };
        renamed.push(base.to_owned());
        entries.push((base.to_owned(), Item::File(key, path)));
    }
    for base in renamed {
        if entries.iter().filter(|(key, _)| *key == base).count() > 1 {
            return Err(error(format!(
                "both `{base}` and `{base}{SUFFIX}` are set; set one"
            )));
        }
    }
    Ok(entries)
}

impl<'de> Deserializer<'de> for Files<'_> {
    type Error = toml::de::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.value {
            Value::Table(table) => visitor.visit_map(Map::new(entries(table, None)?, self.read)),
            Value::Array(items) => {
                let len = items.len();
                let mut seq = Seq {
                    items: items.into_iter(),
                    read: self.read,
                };
                let value = visitor.visit_seq(&mut seq)?;
                if seq.items.len() == 0 {
                    Ok(value)
                } else {
                    Err(de::Error::invalid_length(len, &"fewer elements in array"))
                }
            }
            other => other.deserialize_any(visitor),
        }
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self.value {
            Value::Table(table) => {
                visitor.visit_map(Map::new(entries(table, Some(fields))?, self.read))
            }
            other => other.deserialize_struct(name, fields, visitor),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        // No setting holds a secret inside an enum's data, so toml's own reading serves.
        self.value.deserialize_enum(name, variants, visitor)
    }

    serde::forward_to_deserialize_any! {
        bool u8 u16 u32 u64 i8 i16 i32 i64 f32 f64 char str string unit seq
        bytes byte_buf map unit_struct tuple_struct tuple ignored_any identifier
    }
}

struct Map<'a> {
    entries: std::vec::IntoIter<(String, Item)>,
    next: Option<Item>,
    read: &'a mut Vec<(String, Secret)>,
}

impl<'a> Map<'a> {
    fn new(entries: Vec<(String, Item)>, read: &'a mut Vec<(String, Secret)>) -> Self {
        Self {
            entries: entries.into_iter(),
            next: None,
            read,
        }
    }
}

impl<'de> MapAccess<'de> for Map<'_> {
    type Error = toml::de::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        let Some((key, item)) = self.entries.next() else {
            return Ok(None);
        };
        self.next = Some(item);
        seed.deserialize(Value::String(key)).map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        match self.next.take() {
            Some(Item::Value(value)) => seed.deserialize(Files::new(value, self.read)),
            Some(Item::File(key, path)) => {
                let secret = read(&key, &path).map_err(error)?;
                self.read.push((path.clone(), Secret::new(secret.clone())));
                seed.deserialize(SecretFile { key, path, secret })
            }
            None => Err(error("a value was asked for before its key")),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.entries.len())
    }
}

struct Seq<'a> {
    items: std::vec::IntoIter<Value>,
    read: &'a mut Vec<(String, Secret)>,
}

impl<'de> SeqAccess<'de> for Seq<'_> {
    type Error = toml::de::Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        match self.items.next() {
            Some(value) => seed.deserialize(Files::new(value, self.read)).map(Some),
            None => Ok(None),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.items.len())
    }
}

/// A secret read from a file, for a [`Secret`] alone: it is handed over as the marked table
/// [`Secret`]'s deserialisation takes, so the secret remembers its file. A reader that takes any
/// value (a plugin that reads its section into a table first, as the PostgreSQL coordinator
/// does) gets that table too, and its own later deserialisation of a [`Secret`] reads it; a
/// reader that wants a string or another plain value is told only a secret comes from a file.
struct SecretFile {
    key: String,
    path: String,
    secret: String,
}

impl SecretFile {
    fn marked(self) -> Value {
        let mut marked = Table::new();
        marked.insert(Secret::FILE_VALUE.to_owned(), Value::String(self.secret));
        marked.insert(Secret::FILE_PATH.to_owned(), Value::String(self.path));
        Value::Table(marked)
    }

    fn refused<T>(&self) -> Result<T, toml::de::Error> {
        Err(error(format!(
            "{}: only a secret can be read from a file",
            self.key
        )))
    }
}

/// Plain values a [`SecretFile`] refuses.
macro_rules! refuse {
    ($($method:ident)*) => {
        $(
            fn $method<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Self::Error> {
                self.refused()
            }
        )*
    };
}

impl<'de> Deserializer<'de> for SecretFile {
    type Error = toml::de::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.marked().deserialize_any(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        if name != Secret::NEWTYPE {
            return self.refused();
        }
        self.marked().deserialize_any(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_some(self)
    }

    refuse! {
        deserialize_bool deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64
        deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64 deserialize_f32
        deserialize_f64 deserialize_char deserialize_str deserialize_string deserialize_unit
        deserialize_seq deserialize_bytes deserialize_byte_buf deserialize_identifier
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.refused()
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.refused()
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.refused()
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.refused()
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.refused()
    }

    serde::forward_to_deserialize_any! { map ignored_any }
}
