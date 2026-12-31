//! O(N) archive directory tree, natural sorting, and truthful visible row projection.
use pinezip::{Entry, Format, ZipDetails};
use std::{cmp::Ordering, collections::HashMap, sync::Arc};

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct TreeNode {
    pub id: usize,
    pub name: String,
    pub full_path: String,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub direct_files: Vec<usize>,
    pub total_files: usize,
    pub total_bytes: u64,
    /// Sum of compressed file payloads below this node, known only for supported ZIP metadata.
    pub total_packed: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortColumn {
    #[default]
    Name,
    Size,
    PackedSize,
    FileType,
    Modified,
    Ratio,
    Crc,
    Encrypted,
    Method,
    Encoding,
}

#[derive(Clone, Debug)]
pub struct ViewFilter {
    pub dir_path: String,
    pub query: String,
    pub search_all: bool,
    pub category: Option<String>,
    pub sort_col: SortColumn,
    pub sort_asc: bool,
    pub folders_first: bool,
}

impl Default for ViewFilter {
    fn default() -> Self {
        Self {
            dir_path: String::new(),
            query: String::new(),
            search_all: false,
            category: None,
            sort_col: SortColumn::Name,
            sort_asc: true,
            folders_first: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct VisibleRow {
    pub entry_index: Option<usize>,
    pub is_virtual_dir: bool,
    pub dir_path: String,
    pub display_name: String,
    pub size: u64,
    pub packed: Option<u64>,
    pub ratio: Option<f32>,
    pub file_type: String,
    pub modified: Option<(u16, u8, u8)>,
    pub crc: Option<u32>,
    pub encrypted: bool,
    pub method: String,
    pub encoding: &'static str,
}

pub struct ArchiveTree {
    nodes: Vec<TreeNode>,
    path_to_id: HashMap<String, usize>,
    dir_entry_index: HashMap<usize, usize>,
    entries: Arc<[Entry]>,
    zip_details: Option<Arc<[ZipDetails]>>,
    format: Format,
}

impl ArchiveTree {
    pub fn build(
        entries: Arc<[Entry]>,
        zip_details: Option<Arc<[ZipDetails]>>,
        format: Format,
    ) -> Self {
        let valid_zip_details = zip_details.filter(|d| {
            matches!(format, Format::Zip | Format::Zipx | Format::Sfx) && d.len() == entries.len()
        });
        let root = TreeNode {
            id: 0,
            name: String::new(),
            full_path: String::new(),
            parent: None,
            children: Vec::new(),
            direct_files: Vec::new(),
            total_files: 0,
            total_bytes: 0,
            total_packed: None,
        };
        let mut nodes = Vec::with_capacity((entries.len() / 8).max(16));
        nodes.push(root);
        let mut path_to_id = HashMap::with_capacity((entries.len() / 8).max(16));
        path_to_id.insert(String::new(), 0usize);
        let mut dir_entry_index = HashMap::new();

        for (idx, entry) in entries.iter().enumerate() {
            let trimmed = entry.name.trim_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            if entry.dir {
                let id = ensure_dir(&mut nodes, &mut path_to_id, trimmed);
                dir_entry_index.entry(id).or_insert(idx);
            } else {
                let parent_id = match trimmed.rsplit_once('/') {
                    Some((parent_path, _)) => ensure_dir(&mut nodes, &mut path_to_id, parent_path),
                    None => 0,
                };
                nodes[parent_id].direct_files.push(idx);
                nodes[parent_id].total_files += 1;
                nodes[parent_id].total_bytes =
                    nodes[parent_id].total_bytes.saturating_add(entry.size);
            }
        }

        if let Some(details) = &valid_zip_details {
            for node in &mut nodes {
                node.total_packed = node
                    .direct_files
                    .iter()
                    .try_fold(0u64, |sum, &idx| sum.checked_add(details[idx].packed));
            }
        }

        // Accumulate totals bottom-up in O(nodes) because parents always have smaller ids than children.
        for id in (1..nodes.len()).rev() {
            let (files, bytes, parent) = (
                nodes[id].total_files,
                nodes[id].total_bytes,
                nodes[id].parent,
            );
            if let Some(pid) = parent {
                let child_packed = nodes[id].total_packed;
                nodes[pid].total_files += files;
                nodes[pid].total_bytes = nodes[pid].total_bytes.saturating_add(bytes);
                nodes[pid].total_packed = nodes[pid]
                    .total_packed
                    .zip(child_packed)
                    .and_then(|(a, b)| a.checked_add(b));
            }
        }

        Self {
            nodes,
            path_to_id,
            dir_entry_index,
            entries,
            zip_details: valid_zip_details,
            format,
        }
    }

    #[cfg(test)]
    pub fn root(&self) -> &TreeNode {
        &self.nodes[0]
    }

    pub fn node(&self, id: usize) -> Option<&TreeNode> {
        self.nodes.get(id)
    }

    pub fn node_by_path(&self, path: &str) -> Option<&TreeNode> {
        let key = path.trim_matches('/');
        self.path_to_id.get(key).map(|&id| &self.nodes[id])
    }

    #[allow(dead_code)]
    pub fn nodes(&self) -> &[TreeNode] {
        &self.nodes
    }

    #[allow(dead_code)]
    pub fn total_entries(&self) -> usize {
        self.entries.len()
    }

    pub fn visible_rows(&self, filter: &ViewFilter) -> Vec<VisibleRow> {
        let query = filter.query.trim().to_ascii_lowercase();
        let mut rows = Vec::new();
        let category = filter
            .category
            .as_deref()
            .filter(|c| !c.is_empty() && *c != "all");

        if filter.search_all && !query.is_empty() {
            for (idx, entry) in self.entries.iter().enumerate() {
                if entry.dir {
                    continue;
                }
                if !entry.name.to_ascii_lowercase().contains(&query) {
                    continue;
                }
                if let Some(cat) = category
                    && file_category(&entry.name) != cat
                {
                    continue;
                }
                rows.push(self.file_row(idx, entry.name.clone()));
            }
        } else {
            let Some(node) = self.node_by_path(&filter.dir_path) else {
                return rows;
            };
            if category.is_none() {
                for &child_id in &node.children {
                    let child = &self.nodes[child_id];
                    if !query.is_empty() && !child.name.to_ascii_lowercase().contains(&query) {
                        continue;
                    }
                    let entry_index = self.dir_entry_index.get(&child_id).copied();
                    let modified = entry_index
                        .and_then(|i| self.zip_details.as_ref().map(|d| d[i].date))
                        .flatten();
                    rows.push(VisibleRow {
                        entry_index,
                        is_virtual_dir: true,
                        dir_path: child.full_path.clone(),
                        display_name: child.name.clone(),
                        size: child.total_bytes,
                        packed: child.total_packed,
                        ratio: child
                            .total_packed
                            .filter(|_| child.total_bytes > 0)
                            .map(|packed| packed as f32 / child.total_bytes as f32),
                        file_type: "文件夹".into(),
                        modified,
                        crc: None,
                        encrypted: false,
                        method: String::new(),
                        encoding: entry_index.map_or("utf-8", |i| self.entries[i].enc),
                    });
                }
            }
            for &file_idx in &node.direct_files {
                let entry = &self.entries[file_idx];
                let base = entry.name.rsplit('/').next().unwrap_or(&entry.name);
                if !query.is_empty() && !base.to_ascii_lowercase().contains(&query) {
                    continue;
                }
                if let Some(cat) = category
                    && file_category(base) != cat
                {
                    continue;
                }
                rows.push(self.file_row(file_idx, base.to_owned()));
            }
        }

        let sort_col = filter.sort_col;
        let sort_asc = filter.sort_asc;
        let folders_first = filter.folders_first;
        rows.sort_by(|a, b| {
            if folders_first && a.is_virtual_dir != b.is_virtual_dir {
                return if a.is_virtual_dir {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            let ord = match sort_col {
                SortColumn::Name => natural_cmp(&a.display_name, &b.display_name),
                SortColumn::Size => a.size.cmp(&b.size),
                SortColumn::PackedSize => a.packed.cmp(&b.packed),
                SortColumn::FileType => natural_cmp(&a.file_type, &b.file_type),
                SortColumn::Modified => a.modified.cmp(&b.modified),
                SortColumn::Ratio => a.ratio.partial_cmp(&b.ratio).unwrap_or(Ordering::Equal),
                SortColumn::Crc => a.crc.cmp(&b.crc),
                SortColumn::Encrypted => a.encrypted.cmp(&b.encrypted),
                SortColumn::Method => natural_cmp(&a.method, &b.method),
                SortColumn::Encoding => a.encoding.cmp(b.encoding),
            };
            let ord = if sort_asc { ord } else { ord.reverse() };
            ord.then_with(|| natural_cmp(&a.display_name, &b.display_name))
        });
        rows
    }

    fn file_row(&self, idx: usize, display_name: String) -> VisibleRow {
        let entry = &self.entries[idx];
        let details = self.zip_details.as_ref().map(|d| d[idx]);
        let (packed, ratio, encrypted, modified) = if let Some(d) = details
            && !entry.dir
        {
            let ratio = (entry.size > 0).then(|| (d.packed as f32 / entry.size as f32).max(0.0));
            (Some(d.packed), ratio, d.encrypted, d.date)
        } else {
            (None, None, false, None)
        };
        let method = match (self.format, entry.zip_method) {
            (Format::Zip | Format::Zipx | Format::Sfx, Some(0)) => "Store".into(),
            (Format::Zip | Format::Zipx | Format::Sfx, Some(8)) => "Deflate".into(),
            (Format::Zip | Format::Zipx | Format::Sfx, Some(14)) => "LZMA".into(),
            (Format::Zip | Format::Zipx | Format::Sfx, Some(95)) => "XZ".into(),
            (Format::Zip | Format::Zipx | Format::Sfx, Some(99)) => "AES-256".into(),
            (Format::Zip | Format::Zipx | Format::Sfx, Some(m)) => format!("M{m}"),
            (Format::SevenZip, _) => "LZMA2".into(),
            (Format::Tar, _) => "Store".into(),
            _ => String::new(),
        };
        let crc = (entry.zip_method.is_some() || entry.crc != 0).then_some(entry.crc);
        VisibleRow {
            entry_index: Some(idx),
            is_virtual_dir: false,
            dir_path: entry.name.clone(),
            file_type: file_type_label(&display_name),
            display_name,
            size: entry.size,
            packed,
            ratio,
            modified,
            crc,
            encrypted,
            method,
            encoding: entry.enc,
        }
    }
}

fn ensure_dir(
    nodes: &mut Vec<TreeNode>,
    path_to_id: &mut HashMap<String, usize>,
    path: &str,
) -> usize {
    if let Some(&id) = path_to_id.get(path) {
        return id;
    }
    let (parent_id, name) = match path.rsplit_once('/') {
        Some((parent_path, seg)) => (ensure_dir(nodes, path_to_id, parent_path), seg),
        None => (0, path),
    };
    let id = nodes.len();
    nodes.push(TreeNode {
        id,
        name: name.to_owned(),
        full_path: path.to_owned(),
        parent: Some(parent_id),
        children: Vec::new(),
        direct_files: Vec::new(),
        total_files: 0,
        total_bytes: 0,
        total_packed: None,
    });
    nodes[parent_id].children.push(id);
    path_to_id.insert(path.to_owned(), id);
    id
}

fn file_type_label(name: &str) -> String {
    match name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_uppercase())
    {
        Some(ext) if !ext.is_empty() && ext.len() <= 12 => ext,
        _ => "文件".into(),
    }
}

fn file_category(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "svg" | "ico" => "image",
        "txt" | "md" | "json" | "toml" | "yaml" | "yml" | "rs" | "py" | "js" | "ts" | "html"
        | "css" | "xml" | "csv" | "log" | "ini" => "text",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" => "doc",
        "mp4" | "mkv" | "avi" | "mov" | "mp3" | "wav" | "flac" | "ogg" => "media",
        "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "zst" => "archive",
        _ => "other",
    }
}

pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ia, mut ib) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut na = 0u64;
                let mut len_a = 0usize;
                while let Some(&c) = ia.peek()
                    && c.is_ascii_digit()
                {
                    na = na
                        .saturating_mul(10)
                        .saturating_add(u64::from(c as u8 - b'0'));
                    len_a += 1;
                    ia.next();
                }
                let mut nb = 0u64;
                let mut len_b = 0usize;
                while let Some(&c) = ib.peek()
                    && c.is_ascii_digit()
                {
                    nb = nb
                        .saturating_mul(10)
                        .saturating_add(u64::from(c as u8 - b'0'));
                    len_b += 1;
                    ib.next();
                }
                let ord = na.cmp(&nb).then_with(|| len_a.cmp(&len_b));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(ca), Some(cb)) => {
                let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                ia.next();
                ib.next();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(name: &str, size: u64, dir: bool, zip_method: Option<u16>) -> Entry {
        Entry {
            raw_name: Box::default(),
            name: name.to_owned(),
            enc: "utf-8",
            size,
            dir,
            crc: 0,
            zip_method,
        }
    }

    #[test]
    fn natural_cmp_orders_numbers_naturally() {
        let mut names = vec!["file10.txt", "file2.txt", "file1.txt", "File3.txt"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            vec!["file1.txt", "file2.txt", "File3.txt", "file10.txt"]
        );
    }

    #[test]
    fn synthesizes_implicit_directories() {
        let entries: Arc<[Entry]> = vec![
            mk_entry("a/b/c/file1.txt", 10, false, Some(8)),
            mk_entry("a/b/file2.txt", 20, false, Some(0)),
            mk_entry("top.bin", 5, false, Some(8)),
        ]
        .into();
        let tree = ArchiveTree::build(entries, None, Format::Zip);
        assert_eq!(tree.root().full_path, "");
        assert_eq!(tree.root().total_files, 3);
        assert_eq!(tree.root().total_bytes, 35);
        let a = tree.node_by_path("a").unwrap();
        assert_eq!(a.total_files, 2);
        assert_eq!(a.total_bytes, 30);
        let rows = tree.visible_rows(&ViewFilter::default());
        assert_eq!(rows.len(), 2);
        assert!(rows[0].is_virtual_dir && rows[0].display_name == "a");
        assert!(!rows[1].is_virtual_dir && rows[1].display_name == "top.bin");
    }

    #[test]
    fn zip_directory_aggregates_only_real_file_payload_sizes() {
        let entries: Arc<[Entry]> = vec![
            mk_entry("a/b/file1.txt", 100, false, Some(8)),
            mk_entry("a/file2.txt", 200, false, Some(8)),
            mk_entry("a/", 0, true, Some(0)),
        ]
        .into();
        let details: Arc<[ZipDetails]> = vec![
            ZipDetails {
                packed: 50,
                encrypted: false,
                date: None,
            },
            ZipDetails {
                packed: 100,
                encrypted: false,
                date: None,
            },
            ZipDetails {
                packed: 9,
                encrypted: false,
                date: None,
            },
        ]
        .into();
        let tree = ArchiveTree::build(entries.clone(), Some(details.clone()), Format::Zip);
        let rows = tree.visible_rows(&ViewFilter::default());
        assert_eq!(rows[0].size, 300);
        assert_eq!(rows[0].packed, Some(150));
        assert_eq!(rows[0].ratio, Some(0.5));
        let tree = ArchiveTree::build(entries, Some(details), Format::SevenZip);
        assert_eq!(tree.visible_rows(&ViewFilter::default())[0].packed, None);
    }

    #[test]
    fn no_fabricated_ratio_for_7z_or_tar() {
        let entries: Arc<[Entry]> = vec![mk_entry("data.bin", 100, false, None)].into();
        let fake_details: Arc<[ZipDetails]> = vec![ZipDetails {
            packed: 50,
            encrypted: false,
            date: None,
        }]
        .into();
        for fmt in [Format::SevenZip, Format::Tar] {
            let tree = ArchiveTree::build(entries.clone(), Some(fake_details.clone()), fmt);
            let rows = tree.visible_rows(&ViewFilter::default());
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].packed, None);
            assert_eq!(rows[0].ratio, None);
        }
    }

    #[test]
    fn builds_100k_entries_fast() {
        let mut list = Vec::with_capacity(100_000);
        for i in 0..100_000usize {
            let d1 = i % 20;
            let d2 = (i / 20) % 50;
            list.push(mk_entry(
                &format!("d{d1}/s{d2}/file_{i}.txt"),
                128,
                false,
                None,
            ));
        }
        let entries: Arc<[Entry]> = list.into();
        let start = std::time::Instant::now();
        let tree = ArchiveTree::build(entries, None, Format::SevenZip);
        assert_eq!(tree.root().total_files, 100_000);
        assert_eq!(tree.root().total_bytes, 12_800_000);
        assert!(start.elapsed().as_secs() < 5);
    }
}
