//! Shared path and size policy for disk archives and read-only nested listings.
use super::{Entry, Status, checkpoint, names, safe};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    io::{Read, Seek},
    sync::atomic::AtomicBool,
};
use zip::ZipArchive;

pub(crate) const MAX_ITEMS: usize = 100_000;
pub(crate) const MAX_TOTAL: u64 = 32 << 30;
pub(crate) const MAX_FILE: u64 = 8 << 30;
pub(crate) const MAX_RATIO: u64 = 2_000;

#[derive(Default)]
pub(crate) struct Index {
    pub items: Vec<Entry>,
    pub zip_details: Vec<super::ZipDetails>,
    pub total: u64,
    pub tar_links: super::tar_links::TarLinks,
    seen: HashMap<String, bool>,
}

impl Index {
    pub fn push(&mut self, item: Entry) -> Result<()> {
        safe(&item.name)?;
        policy!(self.items.len() < MAX_ITEMS, "entry limit");
        policy!(
            (!item.dir || item.size == 0) && item.size <= MAX_FILE,
            "entry size limit"
        );
        policy!(
            self.seen
                .insert(item.name.to_lowercase(), item.dir)
                .is_none(),
            "duplicate {}",
            item.name
        );
        self.total += item.size;
        policy!(self.total <= MAX_TOTAL, "total limit");
        self.items.push(item);
        Ok(())
    }

    pub fn check_parents(&self) -> Result<()> {
        for k in self.seen.keys() {
            for (j, _) in k.match_indices('/') {
                policy!(self.seen.get(&k[..j]) != Some(&false), "parent is a file");
            }
        }
        Ok(())
    }

    pub fn zip<R: Read + Seek>(
        zip: &mut ZipArchive<R>,
        headers: &mut (impl Read + Seek),
        mode: &str,
        overrides: &HashMap<usize, String>,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        policy!(zip.len() <= MAX_ITEMS, "entry limit");
        policy!(!zip.has_duplicate_names(), "duplicate ZIP names");
        ensure!(
            overrides
                .iter()
                .all(|(i, m)| *i < zip.len() && super::MODES.contains(&m.as_str())),
            "invalid entry encoding override"
        );
        let mut details = Vec::with_capacity(zip.len());
        let mut raw_entries = Vec::with_capacity(zip.len());
        for i in 0..zip.len() {
            checkpoint(cancel)?;
            let z = zip.by_index_raw(i)?;
            policy!(!z.is_symlink(), "link");
            let header = names::Header::read(headers, z.central_header_start(), true)
                .context(Status::Corrupt)?;
            let local =
                names::Header::read(headers, z.header_start(), false).context(Status::Corrupt)?;
            if local.encrypted != header.encrypted
                || local.aes != header.aes
                || local.method != header.method
                || local.raw != header.raw
                || local.utf8 != header.utf8
                || (local.unicode.is_some() && local.unicode != header.unicode)
            {
                return Err(anyhow::anyhow!("inconsistent ZIP names").context(Status::Corrupt));
            }
            policy!(
                z.size() <= z.compressed_size().saturating_mul(MAX_RATIO),
                "compression ratio limit"
            );
            details.push(super::ZipDetails {
                packed: z.compressed_size(),
                encrypted: header.encrypted,
                date: z.last_modified().map(|d| (d.year(), d.month(), d.day())),
            });
            raw_entries.push((header, z.size(), z.is_dir(), z.crc32()));
        }
        let prior = if mode == "auto" {
            let samples: Vec<&[u8]> = raw_entries
                .iter()
                .enumerate()
                .filter(|(i, (header, _, _, _))| {
                    !header.utf8 && header.unicode.is_none() && !overrides.contains_key(i)
                })
                .map(|(_, (header, _, _, _))| header.raw.as_slice())
                .collect();
            if samples.len() >= 2 {
                super::infer_archive_prior(samples)
            } else {
                None
            }
        } else {
            None
        };
        let mut index = Self {
            zip_details: details,
            ..Default::default()
        };
        for (i, (header, size, is_dir, crc)) in raw_entries.into_iter().enumerate() {
            let override_mode = overrides.get(&i).map(String::as_str);
            let (name, enc) = header.name_with_prior(
                override_mode.unwrap_or(mode),
                if override_mode.is_some() { None } else { prior },
            )?;
            let name = name.replace('\\', "/");
            let dir = is_dir || name.ends_with('/');
            index.push(Entry {
                raw_name: header.raw.into_boxed_slice(),
                name: name.strip_suffix('/').unwrap_or(&name).to_owned(),
                enc,
                size,
                dir,
                crc,
                zip_method: Some(header.method),
            })?;
        }
        index.check_parents()?;
        Ok(index)
    }
}
