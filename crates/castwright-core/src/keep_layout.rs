// SPDX-License-Identifier: AGPL-3.0-or-later
//! Saving an edited config without rewriting the file (#140): the new config is merged into
//! the file as it stands, so comments, key order and formatting survive everywhere an edit
//! didn't reach.
//!
//! - A value that didn't change keeps its text, and its trailing comment, exactly.
//! - A value that changed takes the new value and keeps the old one's comments.
//! - `[[source]]`, `[[scene]]` and other arrays of tables match entries by `id`, or for scene
//!   items by their content and then their place, so a moved item keeps its comments.
//! - A key the new config leaves out stays when the file still reads as the same config with
//!   it, like `compositor = "wgpu"` that serde skips as the default; otherwise it goes.
//!
//! The caller checks the result reads back as the config it saved, and writes the plain
//! serialization if it doesn't, so a merge can never save the wrong config.

use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value};

/// A step into a document: a key in a table, or an entry of an array of tables.
#[derive(Debug, Clone, PartialEq)]
enum Step {
    Key(String),
    Index(usize),
}

/// Where the merge could keep the file's own text instead of the new config's: a key the new
/// config leaves out (kept unless dropped), or a value written differently (the new one unless
/// the old is restored).
#[derive(Debug, Clone)]
enum Choice {
    Drop(Vec<Step>),
    Restore(Vec<Step>, Item),
    /// A key only the new config has, like a default serde writes out: kept unless the file
    /// reads the same without it.
    Added(Vec<Step>),
}

/// `new` (a config serialized from scratch) merged into `old` (the file it replaces).
/// `reads_right` says whether a text reads back as the config being saved. `None` if either
/// isn't TOML, or no merge reads right.
pub fn merge(old: &str, new: &str, reads_right: impl Fn(&str) -> bool) -> Option<String> {
    let mut doc: DocumentMut = old.parse().ok()?;
    let fresh: DocumentMut = new.parse().ok()?;
    let mut choices = Vec::new();
    merge_table(
        doc.as_table_mut(),
        fresh.as_table(),
        &mut Vec::new(),
        &mut choices,
    );
    renumber(doc.as_table_mut(), &mut 0);

    // The new config everywhere, then the file's own text back wherever it reads the same.
    let with = |keep: &[usize]| {
        let mut d = doc.clone();
        for (i, c) in choices.iter().enumerate() {
            match c {
                Choice::Drop(path) if !keep.contains(&i) => remove(d.as_table_mut(), path),
                Choice::Restore(path, item) if keep.contains(&i) => {
                    set(d.as_table_mut(), path, item.clone())
                }
                Choice::Added(path) if keep.contains(&i) => remove(d.as_table_mut(), path),
                _ => {}
            }
        }
        d.to_string()
    };
    let strict = with(&[]);
    if !reads_right(&strict) {
        return None;
    }
    let keep: Vec<usize> = (0..choices.len())
        .filter(|&i| reads_right(&with(&[i])))
        .collect();
    let text = with(&keep);
    Some(if reads_right(&text) { text } else { strict })
}

fn merge_table(old: &mut Table, new: &Table, path: &mut Vec<Step>, choices: &mut Vec<Choice>) {
    for (key, item) in new.iter() {
        path.push(Step::Key(key.to_string()));
        // The file may write a table inline (`transform = { … }`) or an array of tables as
        // an array (`filters = [{ … }]`): compare them in the file's form.
        let item = match (old.get(key), item) {
            (Some(Item::Value(Value::InlineTable(_))), Item::Table(t)) => {
                let mut it = t.clone().into_inline_table();
                it.fmt();
                Item::Value(Value::InlineTable(it))
            }
            (Some(Item::Value(Value::Array(_))), Item::ArrayOfTables(a)) => {
                let mut arr = a.clone().into_array();
                arr.fmt();
                Item::Value(Value::Array(arr))
            }
            _ => item.clone(),
        };
        match old.get_mut(key) {
            None => {
                old.insert(key, item);
                // Whole new tables and entries are real additions; a new plain value may be
                // a default the file never spelled out.
                if old.get(key).is_some_and(Item::is_value) {
                    choices.push(Choice::Added(path.clone()));
                }
            }
            Some(Item::Table(o)) if item.is_table() => {
                merge_table(o, item.as_table().unwrap(), path, choices)
            }
            Some(Item::ArrayOfTables(o)) if item.is_array_of_tables() => {
                merge_tables(o, item.as_array_of_tables().unwrap(), path, choices)
            }
            Some(Item::Value(o)) if item.is_value() => {
                let n = item.as_value().unwrap();
                if !same(o, n) {
                    let before = Item::Value(o.clone());
                    let decor = o.decor().clone();
                    *o = n.clone();
                    *o.decor_mut() = decor;
                    choices.push(Choice::Restore(path.clone(), before));
                }
            }
            Some(_) => {
                // A different kind of item: start the key afresh so no old decor sticks.
                old.remove(key);
                old.insert(key, item);
            }
        }
        path.pop();
    }
    for key in old.iter().map(|(k, _)| k.to_string()).collect::<Vec<_>>() {
        if !new.contains_key(&key) {
            let mut p = path.clone();
            p.push(Step::Key(key));
            choices.push(Choice::Drop(p));
        }
    }
}

/// Match each new entry to an old one (by `id`, else by content, else by place), merge it
/// into that, and drop old entries nothing matched.
fn merge_tables(
    old: &mut ArrayOfTables,
    new: &ArrayOfTables,
    path: &mut Vec<Step>,
    choices: &mut Vec<Choice>,
) {
    let olds: Vec<Table> = old.iter().cloned().collect();
    let mut used = vec![false; olds.len()];
    let id = |t: &Table| t.get("id").and_then(|i| i.as_str()).map(str::to_string);
    let mut matched: Vec<Option<usize>> = new
        .iter()
        .map(|n| {
            let nid = id(n)?;
            let i = (0..olds.len()).find(|&i| !used[i] && id(&olds[i]).as_deref() == Some(&nid))?;
            used[i] = true;
            Some(i)
        })
        .collect();
    for (j, n) in new.iter().enumerate() {
        if matched[j].is_none() && id(n).is_none() {
            matched[j] = (0..olds.len()).find(|&i| !used[i] && same_table(&olds[i], n));
            if let Some(i) = matched[j] {
                used[i] = true;
            }
        }
    }
    for (j, n) in new.iter().enumerate() {
        if matched[j].is_none()
            && id(n).is_none()
            && j < olds.len()
            && !used[j]
            && id(&olds[j]).is_none()
        {
            matched[j] = Some(j);
            used[j] = true;
        }
    }
    let mut out = ArrayOfTables::new();
    for (j, n) in new.iter().enumerate() {
        let t = match matched[j] {
            Some(i) => {
                let mut t = olds[i].clone();
                path.push(Step::Index(j));
                merge_table(&mut t, n, path, choices);
                path.pop();
                t
            }
            None => n.clone(),
        };
        let mut t = t;
        // Spacing above a header belongs to the slot, so a moved entry doesn't drag its blank
        // lines along; a comment above it is the entry's own, so that does move with it.
        if let Some(slot) = olds.get(j) {
            let comment = |t: &Table| {
                t.decor()
                    .prefix()
                    .and_then(|p| p.as_str())
                    .is_some_and(|p| p.contains('#'))
            };
            if !comment(&t) {
                let suffix = t.decor().suffix().cloned();
                match slot.decor().prefix() {
                    Some(p) if !comment(slot) => {
                        let p = p.clone();
                        t.decor_mut().set_prefix(p)
                    }
                    Some(_) => t.decor_mut().set_prefix(if j == 0 { "" } else { "\n" }),
                    None => {
                        t.decor_mut().clear();
                        if let Some(sfx) = suffix {
                            t.decor_mut().set_suffix(sfx);
                        }
                    }
                }
            }
        }
        out.push(t);
    }
    *old = out;
}

/// Number every table in reading order, so moved and added `[[…]]` entries print where they
/// now belong.
fn renumber(table: &mut Table, next: &mut isize) {
    for (_, item) in table.iter_mut() {
        match item {
            Item::Table(t) => {
                if !t.is_implicit() {
                    t.set_position(Some(*next));
                    *next += 1;
                }
                renumber(t, next);
            }
            Item::ArrayOfTables(a) => {
                for t in a.iter_mut() {
                    t.set_position(Some(*next));
                    *next += 1;
                    renumber(t, next);
                }
            }
            _ => {}
        }
    }
}

/// The table `steps` lead to.
fn table_at<'a>(root: &'a mut Table, steps: &[Step]) -> Option<&'a mut Table> {
    let mut table = root;
    let mut steps = steps.iter();
    while let Some(step) = steps.next() {
        let Step::Key(key) = step else { return None };
        table = match table.get_mut(key)? {
            Item::Table(t) => t,
            Item::ArrayOfTables(a) => {
                let Some(Step::Index(i)) = steps.next() else {
                    return None;
                };
                a.get_mut(*i)?
            }
            _ => return None,
        };
    }
    Some(table)
}

fn remove(root: &mut Table, path: &[Step]) {
    if let Some((Step::Key(key), parents)) = path.split_last()
        && let Some(t) = table_at(root, parents)
    {
        t.remove(key);
    }
}

fn set(root: &mut Table, path: &[Step], item: Item) {
    if let Some((Step::Key(key), parents)) = path.split_last()
        && let Some(slot) = table_at(root, parents).and_then(|t| t.get_mut(key))
    {
        *slot = item;
    }
}

/// The same value, whatever its formatting: `1920` and `1920.0` included.
fn same(a: &Value, b: &Value) -> bool {
    match (plain(a), plain(b)) {
        (Some(a), Some(b)) => same_plain(&a, &b),
        _ => false,
    }
}

fn plain(v: &Value) -> Option<toml::Value> {
    let mut v = v.clone();
    v.decor_mut().clear();
    let t: toml::Table = toml::from_str(&format!("v = {v}")).ok()?;
    t.get("v").cloned()
}

fn same_plain(a: &toml::Value, b: &toml::Value) -> bool {
    use toml::Value::*;
    match (a, b) {
        (Integer(i), Float(f)) | (Float(f), Integer(i)) => *i as f64 == *f,
        (Array(x), Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same_plain(a, b))
        }
        (Table(x), Table(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| same_plain(v, w)))
        }
        _ => a == b,
    }
}

fn same_table(a: &Table, b: &Table) -> bool {
    let plain = |t: &Table| -> Option<toml::Value> {
        let mut d = DocumentMut::new();
        d.insert("t", Item::Table(t.clone()));
        let parsed: toml::Table = toml::from_str(&d.to_string()).ok()?;
        parsed.get("t").cloned()
    };
    match (plain(a), plain(b)) {
        (Some(a), Some(b)) => same_plain(&a, &b),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reads_as(want: &str) -> impl Fn(&str) -> bool + '_ {
        move |text| {
            let a: Result<toml::Table, _> = toml::from_str(text);
            let b: toml::Table = toml::from_str(want).unwrap();
            a.is_ok_and(|a| same_plain(&toml::Value::Table(a), &toml::Value::Table(b)))
        }
    }

    #[test]
    fn comments_and_untouched_values_survive_a_change() {
        let old = "# my bench\nname = 'bench'  # quoted my way\n\n[canvas]\nwidth = 1920 # full HD\nfps = 30\n";
        let new = "name = \"bench\"\n\n[canvas]\nwidth = 1280\nfps = 30\n";
        let out = merge(old, new, reads_as(new)).unwrap();
        assert_eq!(
            out,
            "# my bench\nname = 'bench'  # quoted my way\n\n[canvas]\nwidth = 1280 # full HD\nfps = 30\n"
        );
    }

    #[test]
    fn a_left_out_default_stays_and_a_cleared_key_goes() {
        let old = "[canvas]\ncompositor = \"wgpu\" # the default anyway\nmask = \"a.png\"\n";
        let new = "[canvas]\n";
        // The config reads `compositor` the same whether it's there or not; `mask` it doesn't.
        let reads_right = |t: &str| !t.contains("mask");
        let out = merge(old, new, reads_right).unwrap();
        assert_eq!(
            out,
            "[canvas]\ncompositor = \"wgpu\" # the default anyway\n"
        );
    }

    #[test]
    fn entries_match_by_id_and_moves_keep_their_comments() {
        let old = "\
[[source]]
# the overhead camera
id = \"cam\"
fps = 30

[[source]]
id = \"pixy\" # on the arm
fps = 30
";
        let new = "\
[[source]]
id = \"pixy\"
fps = 60

[[source]]
id = \"cam\"
fps = 30
";
        let out = merge(old, new, reads_as(new)).unwrap();
        assert_eq!(
            out,
            "\
[[source]]
id = \"pixy\" # on the arm
fps = 60

[[source]]
# the overhead camera
id = \"cam\"
fps = 30
"
        );
    }

    #[test]
    fn items_without_ids_match_by_content_then_place() {
        let old = "\
[[scene]]
id = \"main\"

[[scene.items]]
source = \"a\" # bottom

[[scene.items]]
source = \"b\" # top
";
        // b moved below a, and a new item c on top.
        let new = "\
[[scene]]
id = \"main\"

[[scene.items]]
source = \"b\"

[[scene.items]]
source = \"a\"

[[scene.items]]
source = \"c\"
";
        let out = merge(old, new, reads_as(new)).unwrap();
        assert!(
            out.contains("source = \"b\" # top\n\n[[scene.items]]\nsource = \"a\" # bottom"),
            "{out}"
        );
        assert!(out.ends_with("[[scene.items]]\nsource = \"c\"\n"), "{out}");
    }

    #[test]
    fn integers_and_floats_of_the_same_value_keep_the_files_spelling() {
        let old = "[t]\nwidth = 1920\n";
        let new = "[t]\nwidth = 1920.0\n";
        assert_eq!(merge(old, new, |_| true).unwrap(), old);
    }

    #[test]
    fn a_merge_that_reads_wrong_gives_up() {
        assert_eq!(merge("a = 1\n", "a = 2\n", |_| false), None);
        assert_eq!(merge("not toml = = 1", "a = 2\n", |_| true), None);
    }
}
