//! Bringing what changed in a manifest someone else keeps into this system's own.
//!
//! The two are never the same: this system's has a user, a computer name, a disk
//! and whatever was changed here since. So the new version isn't applied as it is.
//! What changed between the version seen last and the new one is made here too.
//!
//! Where both changed the same thing, this system's stays: someone at this
//! computer chose it.

use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// What a thing in a list is known by, so that a change to it isn't another one.
const NAMES: [&str; 9] = ["id", "path", "name", "ssid", "keys", "url", "source", "when", "if"];

/// `ours` with what makes `theirs` of `base`, and where that couldn't be done
/// since ours was changed as well.
pub(crate) fn three_way(base: &Value, theirs: &Value, ours: &Value) -> (Value, Vec<String>) {
    let mut kept = Vec::new();
    let merged = value(Some(base), Some(theirs), Some(ours), "", &mut kept);
    (merged.unwrap_or(Value::Null), kept)
}

fn value(base: Option<&Value>, theirs: Option<&Value>, ours: Option<&Value>, at: &str, kept: &mut Vec<String>) -> Option<Value> {
    if theirs == base || theirs == ours {
        return ours.cloned();
    }
    if ours == base {
        return theirs.cloned();
    }
    match (theirs, ours) {
        (Some(Value::Object(t)), Some(Value::Object(o))) => {
            let none = Map::new();
            let b = base.and_then(Value::as_object).unwrap_or(&none);
            let keys: BTreeSet<&String> = o.keys().chain(t.keys()).collect();
            let each = keys.into_iter().filter_map(|k| {
                let at = if at.is_empty() { k.clone() } else { format!("{at}.{k}") };
                Some((k.clone(), value(b.get(k), t.get(k), o.get(k), &at, kept)?))
            });
            Some(Value::Object(each.collect()))
        }
        (Some(Value::Array(t)), Some(Value::Array(o))) => {
            let b = base.and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            Some(Value::Array(list(b, t, o, at, kept)))
        }
        _ => {
            kept.push(at.to_string());
            ours.cloned()
        }
    }
}

fn list(base: &[Value], theirs: &[Value], ours: &[Value], at: &str, kept: &mut Vec<String>) -> Vec<Value> {
    // By name where each has one of its own, or else by all of what it is.
    let named = [base, theirs, ours].into_iter().all(|l| {
        let mut seen = BTreeSet::new();
        l.iter().all(|v| seen.insert(name(v)))
    });
    let key = |v: &Value| if named { name(v) } else { v.to_string() };
    let find = |l: &[Value], k: &str| l.iter().find(|v| key(v) == k).cloned();

    let mut out: Vec<Value> = Vec::new();
    for o in ours {
        let k = key(o);
        let at = format!("{at}: {}", short(&k));
        out.extend(value(find(base, &k).as_ref(), find(theirs, &k).as_ref(), Some(o), &at, kept));
    }
    let mut before: Option<String> = None;
    for t in theirs {
        let k = key(t);
        if find(ours, &k).is_none() {
            match find(base, &k) {
                // Taken out here.
                Some(b) if b == *t => {}
                Some(_) => kept.push(format!("{at}: {}", short(&k))),
                // After what it comes after there, since order can matter.
                None => {
                    let place = match &before {
                        Some(b) => out.iter().position(|v| key(v) == *b).map_or(out.len(), |i| i + 1),
                        None => 0,
                    };
                    out.insert(place, t.clone());
                }
            }
        }
        if out.iter().any(|v| key(v) == k) {
            before = Some(k);
        }
    }
    out
}

fn name(v: &Value) -> String {
    let of = |o: &Map<String, Value>| {
        NAMES.iter().find_map(|n| o.get(*n)).map(|v| v.as_str().map_or_else(|| v.to_string(), String::from))
    };
    match v {
        Value::String(s) => s.clone(),
        Value::Object(o) => of(o).unwrap_or_else(|| v.to_string()),
        _ => v.to_string(),
    }
}

fn short(name: &str) -> String {
    let line = name.lines().next().unwrap_or_default();
    line.chars().take(60).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn merged(base: Value, theirs: Value, ours: Value) -> (Value, Vec<String>) {
        three_way(&base, &theirs, &ours)
    }

    #[test]
    fn what_changed_there_comes_in_and_what_is_set_here_stays() {
        let (m, kept) = merged(
            json!({"packages": ["git", "htop", "vim"], "system": {"hostname": "box", "zram": false}, "desktop": "sway"}),
            json!({"packages": ["git", "vim", "btop"], "system": {"hostname": "box", "zram": true}, "desktop": "niri"}),
            json!({"packages": ["git", "htop", "vim", "gimp"], "system": {"hostname": "laptop", "zram": false}, "desktop": "sway",
                   "disk": {"filesystem": "btrfs"}, "users": [{"name": "ada"}]}),
        );
        assert_eq!(
            m,
            json!({"packages": ["git", "vim", "btop", "gimp"], "system": {"hostname": "laptop", "zram": true}, "desktop": "niri",
                   "disk": {"filesystem": "btrfs"}, "users": [{"name": "ada"}]})
        );
        assert!(kept.is_empty(), "{kept:?}");
    }

    #[test]
    fn where_both_changed_it_this_systems_stays_and_that_is_said() {
        let (m, kept) = merged(
            json!({"desktop": "sway", "files": [{"path": "/a", "content": "1"}, {"path": "/b", "content": "1"}]}),
            json!({"desktop": "niri", "files": [{"path": "/a", "content": "2"}, {"path": "/b", "content": "2"}]}),
            json!({"desktop": "i3", "files": [{"path": "/a", "content": "mine"}]}),
        );
        assert_eq!(m, json!({"desktop": "i3", "files": [{"path": "/a", "content": "mine"}]}));
        assert_eq!(kept, ["desktop", "files: /a.content", "files: /b"]);
    }

    #[test]
    fn things_in_a_list_are_told_apart_by_name() {
        let (m, kept) = merged(
            json!([{"path": "/a", "content": "1", "mode": "644"}, {"path": "/gone", "content": "x"}]),
            json!([{"path": "/new", "content": "n"}, {"path": "/a", "content": "2", "mode": "644"}]),
            json!([{"path": "/a", "content": "1", "mode": "600"}, {"path": "/gone", "content": "x"}, {"path": "/mine", "content": "m"}]),
        );
        assert_eq!(m, json!([{"path": "/new", "content": "n"}, {"path": "/a", "content": "2", "mode": "600"}, {"path": "/mine", "content": "m"}]));
        assert!(kept.is_empty());
        // Two with the same name are only the same when all of it is.
        let two = |c: &str| json!([{"when": {"gpu": "amd"}, "packages": ["a"]}, {"when": {"gpu": "amd"}, "packages": [c]}]);
        assert_eq!(merged(two("b"), two("c"), json!([two("b")[0], two("b")[1], "mine"])).0, json!([two("c")[0], two("c")[1], "mine"]));
    }

    #[test]
    fn order_is_kept_where_it_can_matter() {
        let (m, _) = merged(json!(["one", "three"]), json!(["zero", "one", "two", "three", "four"]), json!(["one", "three", "mine"]));
        assert_eq!(m, json!(["zero", "one", "two", "three", "four", "mine"]));
    }

    #[test]
    fn doing_it_again_changes_nothing() {
        let (base, theirs) = (json!({"packages": ["a"]}), json!({"packages": ["a", "b"], "desktop": "sway"}));
        let once = merged(base.clone(), theirs.clone(), json!({"packages": ["a", "c"]})).0;
        assert_eq!(merged(base, theirs.clone(), once.clone()).0, once);
        // Nor does what was taken back here come again.
        assert_eq!(merged(theirs.clone(), theirs, json!({"packages": ["a"]})).0, json!({"packages": ["a"]}));
    }
}
