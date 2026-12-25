//! Parse events without expanding YAML aliases or constructing tagged objects.
//! Diagnostics carry a position, never a copy of the input text.

use saphyr_parser::{Event, Parser, StrInput};
use std::collections::BTreeMap;

pub struct Node {
    pub line: usize,
    value: Value,
}

enum Value {
    Text(String),
    Sequence(Vec<Node>),
    Mapping(BTreeMap<String, Node>),
}

pub fn at(line: usize, reason: &str) -> String {
    format!("第 {line} 行：{reason}")
}

impl Node {
    pub fn text(&self) -> Result<&str, String> {
        match &self.value {
            Value::Text(value) if !value.is_empty() && !value.chars().any(char::is_control) => {
                Ok(value)
            }
            _ => Err(at(self.line, "需要非空的单行文本")),
        }
    }

    pub fn list(&self) -> Result<&[Node], String> {
        match &self.value {
            Value::Sequence(items) => Ok(items),
            _ => Err(at(self.line, "需要 YAML 列表")),
        }
    }

    pub fn fields(&self) -> Result<&BTreeMap<String, Node>, String> {
        match &self.value {
            Value::Mapping(fields) => Ok(fields),
            _ => Err(at(self.line, "需要 YAML 映射")),
        }
    }

    pub fn require(&self, key: &'static str) -> Result<&Node, String> {
        self.fields()?
            .get(key)
            .ok_or_else(|| at(self.line, &format!("缺少 {key}")))
    }
}

struct Reader<'a> {
    parser: Parser<'a, StrInput<'a>>,
    remaining: usize,
}

impl<'a> Reader<'a> {
    fn next(&mut self) -> Result<(Event<'a>, usize), String> {
        let (event, span) = self
            .parser
            .next()
            .ok_or("YAML 文档未结束")?
            .map_err(|e| at(e.marker().line(), "YAML 语法错误"))?;
        Ok((event, span.start.line()))
    }

    fn node(&mut self, (event, line): (Event<'a>, usize), depth: u8) -> Result<Node, String> {
        if depth > 32 || self.remaining == 0 {
            return Err(at(line, "YAML 层级或节点过多"));
        }
        self.remaining -= 1;
        let value = match event {
            Event::Scalar(s, _, 0, None) => Value::Text(s.into_owned()),
            Event::SequenceStart(0, None) => {
                let mut items = Vec::new();
                loop {
                    let child = self.next()?;
                    if child.0 == Event::SequenceEnd {
                        break;
                    }
                    items.push(self.node(child, depth + 1)?);
                }
                Value::Sequence(items)
            }
            Event::MappingStart(0, None) => {
                let mut fields = BTreeMap::new();
                loop {
                    let child = self.next()?;
                    if child.0 == Event::MappingEnd {
                        break;
                    }
                    let name = self.node(child, depth + 1)?;
                    let key = name.text()?;
                    if key == "<<" || key.len() > 512 || fields.contains_key(key) {
                        return Err(at(name.line, "YAML 键重复、过长或使用了合并键"));
                    }
                    let item = self.next()?;
                    fields.insert(key.to_owned(), self.node(item, depth + 1)?);
                }
                Value::Mapping(fields)
            }
            Event::Alias(_)
            | Event::Scalar(..)
            | Event::MappingStart(..)
            | Event::SequenceStart(..) => {
                return Err(at(line, "不支持 YAML 锚点、别名或标签"));
            }
            _ => return Err(at(line, "YAML 结构错误")),
        };
        Ok(Node { line, value })
    }
}

pub fn parse(input: &str) -> Result<Node, String> {
    let mut reader = Reader {
        parser: Parser::new_from_str(input),
        remaining: 250_000,
    };
    if reader.next()?.0 != Event::StreamStart
        || !matches!(reader.next()?.0, Event::DocumentStart(_))
    {
        return Err("需要一个 YAML 文档".into());
    }
    let first = reader.next()?;
    let root = reader.node(first, 1)?;
    if reader.next()?.0 != Event::DocumentEnd {
        return Err(at(root.line, "YAML 结构错误"));
    }
    let (end, line) = reader.next()?;
    if end != Event::StreamEnd {
        return Err(at(line, "只允许一个 YAML 文档"));
    }
    Ok(root)
}
