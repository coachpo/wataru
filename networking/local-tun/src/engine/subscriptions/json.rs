//! 快照的 JSON 内容。重复的键以最后一个为准，数值都是双精度。
//!
//! 一份快照可以有几十万条规则。字符串尽量借用原文，逐条复制并建立哈希表会占用数倍于文件的内存。

use serde::{
    Deserialize, Deserializer,
    de::{Error, MapAccess, SeqAccess, Visitor},
};
use std::{borrow::Cow, fmt};

pub enum Json<'a> {
    Null,
    Flag(bool),
    Number(f64),
    Text(Cow<'a, str>),
    List(Box<[Self]>),
    /// 键和值按出现的次序排列，键都是 `Text`，可能重复。
    Object(Box<[(Self, Self)]>),
}

impl<'a> Json<'a> {
    /// 只接受严格的 UTF-8，开头可以有 BOM。`null` 等于没有内容。
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let text = str::from_utf8(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data)).ok()?;
        serde_json::from_str(text).ok()?
    }

    /// 对象的字段。没有这个字段，或者自身不是对象时，为 `Null`。
    pub fn get(&self, name: &str) -> &Self {
        let mut fields = self.object().unwrap_or_default().iter().rev();
        fields.find(|(key, _)| key.text() == Some(name)).map_or(&Self::Null, |(_, value)| value)
    }

    /// 是只含这些字段的对象。
    pub fn has_only(&self, names: &[&str]) -> bool {
        let is_known = |(key, _): &(Self, Self)| key.text().is_some_and(|key| names.contains(&key));
        self.object().is_some_and(|fields| fields.iter().all(is_known))
    }

    pub fn object(&self) -> Option<&[(Self, Self)]> {
        if let Self::Object(fields) = self { Some(fields) } else { None }
    }

    pub fn list(&self) -> Option<&[Self]> {
        if let Self::List(items) = self { Some(items) } else { None }
    }

    pub fn text(&self) -> Option<&str> {
        if let Self::Text(text) = self { Some(text) } else { None }
    }

    /// 非空、不含控制字符，且不超过 `limit` 字节的文字。
    pub fn label(&self, limit: usize) -> Option<&str> {
        let has_control = |text: &str| text.bytes().any(|byte| byte.is_ascii_control());
        self.text().filter(|text| (1..=limit).contains(&text.len()) && !has_control(text))
    }

    pub fn number(&self) -> Option<f64> {
        if let Self::Number(number) = self { Some(*number) } else { None }
    }

    pub fn flag(&self) -> Option<bool> {
        if let Self::Flag(flag) = self { Some(*flag) } else { None }
    }
}

impl<'de> Deserialize<'de> for Json<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Reader;

        impl<'de> Visitor<'de> for Reader {
            type Value = Json<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON 值")
            }

            fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
                Ok(Json::Null)
            }

            fn visit_bool<E: Error>(self, flag: bool) -> Result<Self::Value, E> {
                Ok(Json::Flag(flag))
            }

            fn visit_i64<E: Error>(self, number: i64) -> Result<Self::Value, E> {
                Ok(Json::Number(number as f64))
            }

            fn visit_u64<E: Error>(self, number: u64) -> Result<Self::Value, E> {
                Ok(Json::Number(number as f64))
            }

            fn visit_f64<E: Error>(self, number: f64) -> Result<Self::Value, E> {
                Ok(Json::Number(number))
            }

            fn visit_borrowed_str<E: Error>(self, text: &'de str) -> Result<Self::Value, E> {
                Ok(Json::Text(text.into()))
            }

            fn visit_str<E: Error>(self, text: &str) -> Result<Self::Value, E> {
                Ok(Json::Text(text.to_owned().into()))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Self::Value, A::Error> {
                let mut list = Vec::new();
                while let Some(item) = items.next_element()? {
                    list.push(item);
                }
                Ok(Json::List(list.into()))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Self::Value, A::Error> {
                // 绝大多数对象是规则，至多五个字段。
                let mut object = Vec::with_capacity(5);
                while let Some(field) = fields.next_entry()? {
                    object.push(field);
                }
                Ok(Json::Object(object.into()))
            }
        }

        deserializer.deserialize_any(Reader)
    }
}
