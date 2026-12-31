use crate::{Entry, Status, safe, safe_fs};
use anyhow::{Context, Result};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkKind {
    Symbolic,
    Hard,
}

#[derive(PartialEq, Eq)]
pub(crate) struct RawLink {
    pub kind: LinkKind,
    pub target: Vec<u8>,
    pub utf8: bool,
}

struct Link {
    raw: RawLink,
    target: String,
    terminal: Terminal,
}

struct PendingLink {
    raw: RawLink,
    target: String,
    require_directory: bool,
}

#[derive(Clone, Copy)]
enum Terminal {
    File(usize),
    Directory(usize),
}

#[derive(Default)]
pub(crate) struct TarLinks(HashMap<usize, Link>);

impl TarLinks {
    pub fn plan(items: &[Entry], inputs: Vec<(usize, RawLink, String)>) -> Result<Self> {
        if inputs.is_empty() {
            return Ok(Self::default());
        }
        let entries: HashMap<_, _> = items
            .iter()
            .enumerate()
            .map(|(i, e)| (e.name.as_str(), i))
            .collect();
        let mut names: Vec<_> = entries.keys().copied().collect();
        names.sort_unstable();
        let is_directory = |name: &str| {
            if let Some(&i) = entries.get(name) {
                return items[i].dir;
            }
            let prefix = format!("{name}/");
            names
                .get(names.partition_point(|name| *name < prefix.as_str()))
                .is_some_and(|name| name.starts_with(&prefix))
        };
        let mut pending = HashMap::new();
        for (i, raw, target) in inputs {
            pending.insert(
                i,
                PendingLink {
                    target: resolve_target(&items[i].name, raw.kind, &target, &is_directory)?,
                    require_directory: target.ends_with('/')
                        || matches!(target.rsplit('/').next(), Some("." | "..")),
                    raw,
                },
            );
        }
        let mut terminals = vec![None; items.len()];
        let mut active = vec![false; items.len()];
        let mut chain = Vec::new();
        for &start in pending.keys() {
            let mut i = start;
            let terminal = loop {
                if let Some(terminal) = terminals[i] {
                    break terminal;
                }
                policy!(!active[i], "TAR 链接循环");
                active[i] = true;
                chain.push(i);
                let PendingLink { target, raw, .. } = &pending[&i];
                if let Some(&next) = entries.get(target.as_str()) {
                    if let Some(next_link) = pending.get(&next) {
                        policy!(
                            raw.kind == LinkKind::Symbolic || next_link.raw.kind == LinkKind::Hard,
                            "TAR 硬链接目标必须是普通文件"
                        );
                        i = next;
                        continue;
                    }
                    if !items[next].dir {
                        break Terminal::File(next);
                    }
                } else {
                    policy!(is_directory(target), "TAR 链接目标不在归档中: {target}");
                }
                policy!(
                    raw.kind == LinkKind::Symbolic,
                    "TAR 硬链接目标必须是普通文件"
                );
                break Terminal::Directory(i);
            };
            for i in chain.drain(..) {
                policy!(
                    !pending[&i].require_directory || matches!(terminal, Terminal::Directory(_)),
                    "TAR 链接目标必须是目录"
                );
                terminals[i] = Some(terminal);
                active[i] = false;
            }
        }
        let mut dir_edges = Vec::new();
        for (&i, link) in &pending {
            if let Some(Terminal::Directory(terminal)) = terminals[i] {
                debug_assert!(link.raw.kind == LinkKind::Symbolic);
                let dir = parent(&items[i].name).to_lowercase();
                let target = pending[&terminal].target.to_lowercase();
                dir_edges.push((dir, target));
            }
        }
        check_directory_cycles(dir_edges)?;
        Ok(Self(
            pending
                .into_iter()
                .map(|(i, planned)| {
                    (
                        i,
                        Link {
                            raw: planned.raw,
                            target: planned.target,
                            terminal: terminals[i].expect("planned link"),
                        },
                    )
                })
                .collect(),
        ))
    }

    pub fn contains(&self, i: usize) -> bool {
        self.0.contains_key(&i)
    }

    pub fn matches(&self, i: usize, raw: Option<&RawLink>) -> bool {
        self.0.get(&i).map(|link| &link.raw) == raw
    }

    pub fn tar_target(&self, i: usize, name: &str) -> Option<(LinkKind, PathBuf)> {
        let link = self.0.get(&i)?;
        let target = if link.raw.kind == LinkKind::Hard {
            PathBuf::from(&link.target)
        } else {
            relative_target(name, &link.target)
        };
        Some((link.raw.kind, target))
    }

    pub fn materialize(
        &self,
        root: &Path,
        items: &[Entry],
        single: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        for (&i, link) in &self.0 {
            check()?;
            let name = &items[i].name;
            let location = crate::staged_rel(&items[i], single);
            let parent =
                safe_fs::create_dir_all_safe(root, location.parent().context(Status::Policy)?)?;
            let destination = parent.join(location.file_name().context(Status::Policy)?);
            let result = match link.raw.kind {
                LinkKind::Hard => {
                    let Terminal::File(target) = link.terminal else {
                        unreachable!("hard link target is a regular file")
                    };
                    let rel = crate::staged_rel(&items[target], single);
                    let target =
                        safe_fs::create_dir_all_safe(root, rel.parent().context(Status::Policy)?)?
                            .join(rel.file_name().context(Status::Policy)?);
                    safe_fs::ensure_no_reparse_point(&target)?;
                    policy!(target.metadata()?.is_file(), "TAR 硬链接目标必须是普通文件");
                    fs::hard_link(target, &destination)
                }
                LinkKind::Symbolic => create_symlink(
                    &relative_target(name, &link.target),
                    &destination,
                    matches!(link.terminal, Terminal::Directory(_)),
                ),
            };
            result.with_context(|| format!("无法恢复 TAR 链接: {name}"))?;
        }
        Ok(())
    }
}

fn parent(name: &str) -> &str {
    name.rsplit_once('/').map_or("", |(p, _)| p)
}

fn resolve_target(
    name: &str,
    kind: LinkKind,
    target: &str,
    is_directory: &dyn Fn(&str) -> bool,
) -> Result<String> {
    policy!(
        !target.starts_with('/') && !target.is_empty(),
        "TAR 链接目标必须是相对路径"
    );
    let mut parts: Vec<_> = if kind == LinkKind::Symbolic {
        parent(name).split('/').filter(|p| !p.is_empty()).collect()
    } else {
        Vec::new()
    };
    for part in target.trim_end_matches('/').split('/') {
        match part {
            "." => {}
            ".." if kind == LinkKind::Symbolic => {
                policy!(!parts.is_empty(), "TAR 链接目标超出归档根目录");
                policy!(
                    is_directory(&parts.join("/")),
                    "TAR 链接目标的父级必须是归档中的普通目录"
                );
                parts.pop();
            }
            _ => {
                safe(part)?;
                parts.push(part);
                policy!(parts.len() <= 64, "too deep");
            }
        }
    }
    let target = parts.join("/");
    safe(&target)?;
    Ok(target)
}

fn relative_target(name: &str, target: &str) -> PathBuf {
    let parent: Vec<_> = parent(name).split('/').filter(|p| !p.is_empty()).collect();
    let target: Vec<_> = target.split('/').collect();
    let common = parent
        .iter()
        .zip(&target)
        .take_while(|(a, b)| a == b)
        .count();
    let mut path = PathBuf::new();
    for _ in common..parent.len() {
        path.push("..");
    }
    for part in &target[common..] {
        path.push(part);
    }
    path
}

// Directories already have edges from parent to child. Compress intervening
// directory levels since only a symbolic link can add a back edge.
fn check_directory_cycles(edges: Vec<(String, String)>) -> Result<()> {
    let mut ids = HashMap::new();
    for (from, to) in &edges {
        let n = ids.len();
        ids.entry(from.as_str()).or_insert(n);
        let n = ids.len();
        ids.entry(to.as_str()).or_insert(n);
    }
    let mut children = vec![Vec::new(); ids.len()];
    let mut incoming = vec![0usize; ids.len()];
    let mut add = |from: usize, to: usize| {
        children[from].push(to);
        incoming[to] += 1;
    };
    for (from, to) in &edges {
        add(ids[from.as_str()], ids[to.as_str()]);
    }
    for (&dir, &id) in &ids {
        let mut ancestor = dir;
        while !ancestor.is_empty() {
            ancestor = parent(ancestor);
            if let Some(&ancestor_id) = ids.get(ancestor) {
                add(ancestor_id, id);
                break;
            }
        }
    }
    let mut ready: VecDeque<_> = (0..ids.len()).filter(|&i| incoming[i] == 0).collect();
    let mut count = 0;
    while let Some(i) = ready.pop_front() {
        count += 1;
        for &child in &children[i] {
            incoming[child] -= 1;
            if incoming[child] == 0 {
                ready.push_back(child);
            }
        }
    }
    policy!(count == ids.len(), "TAR 目录符号链接循环");
    Ok(())
}

#[cfg(windows)]
fn create_symlink(target: &Path, location: &Path, dir: bool) -> std::io::Result<()> {
    if dir {
        std::os::windows::fs::symlink_dir(target, location)
    } else {
        std::os::windows::fs::symlink_file(target, location)
    }
}

#[cfg(unix)]
fn create_symlink(target: &Path, location: &Path, _dir: bool) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, location)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, dir: bool) -> Entry {
        Entry {
            raw_name: Box::default(),
            name: name.to_owned(),
            enc: "utf-8",
            size: 0,
            dir,
            crc: 0,
            zip_method: None,
        }
    }

    fn link(i: usize, kind: LinkKind, target: &str) -> (usize, RawLink, String) {
        (
            i,
            RawLink {
                kind,
                target: target.as_bytes().to_owned(),
                utf8: true,
            },
            target.to_owned(),
        )
    }

    #[test]
    fn resolves_forward_hard_link_chains_and_implicit_directories() -> Result<()> {
        let items = [
            entry("root/start", false),
            entry("root/next", false),
            entry("root/folder/file", false),
            entry("root/folder-shortcut", false),
        ];
        let plan = TarLinks::plan(
            &items,
            vec![
                link(0, LinkKind::Hard, "root/next"),
                link(1, LinkKind::Hard, "root/folder/file"),
                link(3, LinkKind::Symbolic, "./folder"),
            ],
        )?;
        assert!(matches!(plan.0[&0].terminal, Terminal::File(2)));
        assert!(matches!(plan.0[&3].terminal, Terminal::Directory(3)));
        Ok(())
    }

    #[test]
    fn rejects_link_and_directory_cycles_and_invalid_targets() {
        let items = [
            entry("a", true),
            entry("a/shortcut", false),
            entry("b", true),
            entry("b/shortcut", false),
        ];
        for links in [
            vec![link(1, LinkKind::Symbolic, "shortcut")],
            vec![
                link(1, LinkKind::Symbolic, "../b"),
                link(3, LinkKind::Symbolic, "../a"),
            ],
            vec![link(1, LinkKind::Symbolic, "missing")],
            vec![link(1, LinkKind::Hard, "a")],
        ] {
            let error = TarLinks::plan(&items, links).err().unwrap();
            assert_eq!(Status::classify(&error), Status::Policy);
        }
    }
}
