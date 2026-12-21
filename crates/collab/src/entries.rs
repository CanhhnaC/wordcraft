//! Map entries that hold a whole JSON value, last writer wins per entry. Each entry also records
//! a hash of the value it replaced, so a replica that receives a change made without seeing its
//! own current value knows that two people changed the entry at once and one change was dropped.

use std::collections::{BTreeMap, HashMap};

use loro::{LoroMap, LoroValue, ValueOrContainer};
use serde_json::{Map, Value};

use crate::Error;

const JSON: &str = "j";
const BASE: &str = "b";
const ORDER: &str = "o";

/// The most JSON nodes in one entry (a table with every cell and property counts them all).
const MAX_NODES: usize = 2_000_000;
const MAX_STRING: usize = 4 << 20;

/// Whether a value from the room is within what the model can hold without harm: every
/// fractional number finite (the model holds large ones, as a chart's values, so size is not
/// judged), no string over [`MAX_STRING`], no more than
/// [`MAX_NODES`] nodes. serde already ruled out the wrong shape; this rules out the right shape
/// with absurd content.
pub(crate) fn sane(v: &Value) -> bool {
    let mut todo = vec![v];
    let mut nodes = 0usize;
    while let Some(v) = todo.pop() {
        nodes += 1;
        if nodes > MAX_NODES {
            return false;
        }
        match v {
            Value::Number(n) if n.is_f64() => {
                if !n.as_f64().is_some_and(|f| f.is_finite()) {
                    return false;
                }
            }
            Value::String(s) if s.len() > MAX_STRING => return false,
            Value::Array(a) => todo.extend(a),
            Value::Object(o) => todo.extend(o.values()),
            _ => {}
        }
    }
    true
}

/// Parses an entry's JSON into `T`, or `None` when it is the wrong shape or not [`sane`].
pub(crate) fn parse<T: serde::de::DeserializeOwned>(json: &str) -> Option<T> {
    let v: Value = serde_json::from_str(json).ok()?;
    if !sane(&v) {
        return None;
    }
    serde_json::from_value(v).ok()
}

/// FNV-1a: the same on every platform and build, unlike `DefaultHasher`.
pub(crate) fn hash(s: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h as i64
}

/// One entry as stored.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    pub json: String,
    pub base: i64,
    pub order: Option<i64>,
}

pub(crate) fn read(v: &ValueOrContainer) -> Option<Entry> {
    let ValueOrContainer::Value(LoroValue::Map(m)) = v else { return None };
    let json = match m.get(JSON)? {
        LoroValue::String(s) => s.to_string(),
        _ => return None,
    };
    let base = match m.get(BASE) {
        Some(LoroValue::I64(b)) => *b,
        _ => 0,
    };
    let order = match m.get(ORDER) {
        Some(LoroValue::I64(o)) => Some(*o),
        _ => None,
    };
    Some(Entry { json, base, order })
}

/// Every entry of `map` that parses, by key.
pub(crate) fn all(map: &LoroMap) -> BTreeMap<String, Entry> {
    let mut out = BTreeMap::new();
    map.for_each(|k, v| {
        if let Some(e) = read(&v) {
            out.insert(k.to_string(), e);
        }
    });
    out
}

/// Hashes of what this replica last wrote or read, per map and key: the base of its next write,
/// and what a change from elsewhere is checked against.
#[derive(Default)]
pub(crate) struct Known(HashMap<(&'static str, String), i64>);

impl Known {
    pub(crate) fn put(&mut self, map_name: &'static str, map: &LoroMap, key: &str, json: &str, order: Option<i64>) -> Result<(), Error> {
        self.put_scoped(map_name, key, map, key, json, order)
    }

    /// [`Known::put`] for a map that shares its keys with others of the same `map_name`: `known_key` names the entry in what is remembered.
    pub(crate) fn put_scoped(
        &mut self,
        map_name: &'static str,
        known_key: &str,
        map: &LoroMap,
        key: &str,
        json: &str,
        order: Option<i64>,
    ) -> Result<(), Error> {
        let known_key = known_key.to_string();
        if nesting(json) > MAX_NESTING {
            return Err(Error::TooDeep);
        }
        let base = self.0.get(&(map_name, known_key.clone())).copied().unwrap_or(0);
        let mut items = vec![(JSON.to_string(), LoroValue::from(json)), (BASE.to_string(), LoroValue::I64(base))];
        if let Some(o) = order {
            items.push((ORDER.to_string(), LoroValue::I64(o)));
        }
        map.insert(key, LoroValue::Map(items.into())).map_err(Error::loro)?;
        self.0.insert((map_name, known_key), hash(json));
        Ok(())
    }

    pub(crate) fn delete(&mut self, map_name: &'static str, map: &LoroMap, key: &str) -> Result<(), Error> {
        self.delete_scoped(map_name, key, map, key)
    }

    pub(crate) fn delete_scoped(&mut self, map_name: &'static str, known_key: &str, map: &LoroMap, key: &str) -> Result<(), Error> {
        map.delete(key).map_err(Error::loro)?;
        self.0.remove(&(map_name, known_key.to_string()));
        Ok(())
    }

    /// Notes what a replica read for an entry. Returns whether the value arrived from someone who
    /// had not seen the one this replica held: two changes at once, one of them dropped.
    pub(crate) fn arrived(&mut self, map_name: &'static str, key: &str, entry: Option<&Entry>) -> bool {
        let k = (map_name, key.to_string());
        let held = self.0.get(&k).copied();
        let clash = match (held, entry) {
            (Some(held), Some(e)) => e.base != held && hash(&e.json) != held,
            _ => false,
        };
        match entry {
            Some(e) => {
                self.0.insert(k, hash(&e.json));
            }
            None => {
                self.0.remove(&k);
            }
        }
        clash
    }

    pub(crate) fn seen(&mut self, map_name: &'static str, key: &str, json: &str) {
        self.0.insert((map_name, key.to_string()), hash(json));
    }
}

/// A JSON object split into entries: each field one entry, except arrays of objects that all have
/// distinct `"id"`s (or, as for citation sources, `"tag"`s), which give one entry per element (`field#id`, with its index as the order).
pub(crate) fn split(v: &Value) -> BTreeMap<String, (String, Option<i64>)> {
    let mut out = BTreeMap::new();
    let Value::Object(obj) = v else {
        out.insert(String::new(), (v.to_string(), None));
        return out;
    };
    for (k, field) in obj {
        if let Some(items) = keyed_items(field) {
            for (i, (id, item)) in items.into_iter().enumerate() {
                out.insert(format!("{k}#{id}"), (item.to_string(), Some(i as i64)));
            }
            out.insert(format!("{k}#"), ("[]".to_string(), None));
        } else {
            out.insert(k.clone(), (field.to_string(), None));
        }
    }
    out
}

fn keyed_items(v: &Value) -> Option<Vec<(String, &Value)>> {
    let Value::Array(items) = v else { return None };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id = match item.get("id").or_else(|| item.get("tag"))? {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => return None,
        };
        if !seen.insert(id.clone()) {
            return None;
        }
        out.push((id, item));
    }
    Some(out)
}

/// The JSON object [`split`] made `entries` from. Elements of a split array come in their order,
/// then by id; an entry whose JSON doesn't parse is left out.
pub(crate) fn join(entries: &BTreeMap<String, Entry>) -> Value {
    if let Some(e) = entries.get("") {
        return serde_json::from_str(&e.json).unwrap_or(Value::Null);
    }
    let mut obj = Map::new();
    let mut arrays: BTreeMap<&str, Vec<(i64, &str, Value)>> = BTreeMap::new();
    for (k, e) in entries {
        let Ok(v) = serde_json::from_str::<Value>(&e.json) else { continue };
        if !sane(&v) {
            continue;
        }
        match k.split_once('#') {
            Some((field, "")) => {
                arrays.entry(field).or_default();
            }
            Some((field, id)) => arrays.entry(field).or_default().push((e.order.unwrap_or(i64::MAX), id, v)),
            None => {
                obj.insert(k.clone(), v);
            }
        }
    }
    for (field, mut items) in arrays {
        items.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        obj.insert(field.to_string(), Value::Array(items.into_iter().map(|(_, _, v)| v).collect()));
    }
    Value::Object(obj)
}

/// Writes the entries of `map` so that they hold `new`. Returns whether anything was written.
pub(crate) fn write_split(
    known: &mut Known,
    name: &'static str,
    map: &LoroMap,
    new: &BTreeMap<String, (String, Option<i64>)>,
) -> Result<bool, Error> {
    let old = all(map);
    let mut wrote = false;
    for (k, (json, order)) in new {
        if old.get(k).is_none_or(|e| e.json != *json || e.order != *order) {
            known.put(name, map, k, json, *order)?;
            wrote = true;
        }
    }
    for k in old.keys() {
        if !new.contains_key(k) {
            known.delete(name, map, k)?;
            wrote = true;
        }
    }
    Ok(wrote)
}

/// The most arrays and objects nested in an entry, below what serde_json reads back (128).
const MAX_NESTING: usize = 120;

/// How deep the arrays and objects in `json` nest.
fn nesting(json: &str) -> usize {
    let (mut depth, mut deepest, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for b in json.bytes() {
        if in_string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn entries_with_absurd_content_are_not_read() {
        assert!(sane(&json!({"w": 72.5, "id": 4_000_000_000u64, "t": "text", "xs": [1, 2.5, -3.25]})));
        assert!(sane(&json!({"w": 1.0e300})), "size is not judged, only that a number is finite");
        assert!(!sane(&Value::String("x".repeat(MAX_STRING + 1))));
        let wide = Value::Array(vec![Value::Null; MAX_NODES]);
        assert!(!sane(&wide));
        assert_eq!(parse::<f64>("1e999"), None);
        assert_eq!(parse::<f64>("2.5"), Some(2.5));
    }

    #[test]
    fn nesting_counts_containers_but_not_brackets_in_strings() {
        assert_eq!(nesting(r#"{"a":[1,{"b":"[[[{\"}"}]}"#), 3);
        assert_eq!(nesting("12"), 0);
        let deep = format!("{}{}", "[".repeat(130), "]".repeat(130));
        assert!(nesting(&deep) > MAX_NESTING);
        assert!(serde_json::from_str::<serde_json::Value>(&deep).is_err(), "serde_json can't read it back");
    }

    #[test]
    fn split_objects_join_back_with_their_arrays_in_order() {
        let v = json!({"defaultPara": {"align": "left"}, "styles": [{"id": "Normal", "x": 1}, {"id": "Heading1", "x": 2}], "plain": [1, 2]});
        let entries: BTreeMap<String, Entry> = split(&v).into_iter().map(|(k, (json, order))| (k, Entry { json, base: 0, order })).collect();
        assert!(entries.contains_key("styles#Heading1"));
        assert_eq!(join(&entries), v);
    }

    #[test]
    fn a_change_made_without_seeing_the_held_value_is_a_clash() {
        let mut known = Known::default();
        known.seen("styles", "k", "\"mine\"");
        let theirs_after_mine = Entry { json: "\"theirs\"".into(), base: hash("\"mine\""), order: None };
        assert!(!known.arrived("styles", "k", Some(&theirs_after_mine)));
        let theirs_at_once = Entry { json: "\"other\"".into(), base: hash("\"older\""), order: None };
        assert!(known.arrived("styles", "k", Some(&theirs_at_once)));
    }
}
