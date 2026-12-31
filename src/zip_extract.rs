use super::{
    Archive, Source, checkpoint, copy_checked, extract_output, format,
    positioned_zip::PositionedReader, safe_fs, staged_path, staged_rel,
};
use anyhow::Result;
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
        mpsc,
    },
    time::Duration,
};
use zip::ZipArchive;

enum WorkerReader {
    Independent(File),
    Positioned(io::BufReader<PositionedReader>),
}

impl Read for WorkerReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Independent(f) => f.read(buf),
            Self::Positioned(f) => f.read(buf),
        }
    }
}

impl Seek for WorkerReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Independent(f) => f.seek(to),
            Self::Positioned(f) => f.seek(to),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    archive: &Archive,
    zip: &ZipArchive<File>,
    stage: Option<&Path>,
    threads: usize,
    password: Option<&[u8]>,
    buffered: bool,
    preallocate: bool,
    positioned: bool,
    largest_first: bool,
    check: &(dyn Fn() -> Result<()> + Sync),
    mut progress: impl FnMut(usize, u64),
) -> Result<Vec<PathBuf>> {
    let source = &archive.source;
    let items = &archive.items;
    let mut rels = Vec::new();
    if let Some(stage) = stage {
        rels = items
            .iter()
            .map(|entry| staged_rel(entry, archive.single))
            .collect();
        // Match serial directory creation order, including casing on case-insensitive volumes.
        let mut directories = HashSet::new();
        for (entry, &rel) in items.iter().zip(&rels) {
            check()?;
            let rel_dir = if entry.dir {
                rel
            } else {
                rel.parent().unwrap_or(Path::new(""))
            };
            if directories.insert(rel_dir) {
                safe_fs::create_dir_all_safe(stage, rel_dir)?;
            }
        }
    }

    // Pre-create directories in original order above; only the work queue may be
    // reordered. Published paths still follow original archive traversal order.
    let mut jobs: Vec<usize> = (0..items.len()).collect();
    if largest_first {
        jobs.sort_by(|&a, &b| items[b].size.cmp(&items[a].size).then(a.cmp(&b)));
    }
    // Use a verified source handle shared by independent logical cursors only
    // when explicitly enabled and supported. Never share a mutable seek cursor.
    let shared = if positioned && cfg!(any(windows, unix)) {
        let file = Source::open_file(&source.path)?;
        source.check_handle(&same_file::Handle::from_file(file.try_clone()?)?)?;
        Some(Arc::new(file))
    } else {
        None
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|index| format!("pinezip-zip-{}", index + 1))
        .build()?;
    let metadata = zip.metadata();
    let next = AtomicUsize::new(0);
    let bytes = AtomicU64::new(0);
    let current = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let check_worker = || {
        checkpoint(&stop)?;
        check()
    };
    let (finished, results) = mpsc::channel::<Result<()>>();
    pool.in_place_scope(|scope| {
        for _ in 0..threads {
            let finished = finished.clone();
            let rels = &rels;
            let jobs = &jobs;
            let shared = &shared;
            let next = &next;
            let bytes = &bytes;
            let current = &current;
            let stop = &stop;
            let check_worker = &check_worker;
            let metadata = metadata.clone();
            scope.spawn(move |_| {
                let result = (|| {
                    check_worker()?;
                    let reader = if let Some(file) = shared {
                        WorkerReader::Positioned(io::BufReader::with_capacity(
                            128 << 10,
                            PositionedReader::new(Arc::clone(file))?,
                        ))
                    } else {
                        let file = Source::open_file(&source.path)?;
                        source.check_handle(&same_file::Handle::from_file(file.try_clone()?)?)?;
                        WorkerReader::Independent(file)
                    };
                    // Both paths use verified handles matching the central directory metadata.
                    // The operation also rechecks the source at commit.
                    let mut zip = unsafe { ZipArchive::unsafe_new_with_metadata(reader, metadata) };
                    let mut buffer = vec![0; 128 << 10];
                    loop {
                        check_worker()?;
                        let job = next.fetch_add(1, Relaxed);
                        let Some(&i) = jobs.get(job) else {
                            return Ok(());
                        };
                        let entry = &items[i];
                        let mut input = format::zip_entry(&mut zip, i, entry, password)?;
                        current.store(i, Relaxed);
                        let advance = |n| {
                            bytes.fetch_add(n as u64, Relaxed);
                        };
                        if let Some(stage) = stage
                            && !entry.dir
                        {
                            let file = safe_fs::create_file_safe(stage, rels[i])?;
                            let mut output = extract_output::staged_output(
                                file,
                                entry.size,
                                buffered,
                                preallocate,
                            )?;
                            copy_checked(
                                entry,
                                &mut input,
                                &mut output,
                                &mut buffer,
                                check_worker,
                                advance,
                            )?;
                            // Propagate buffered-write errors before the worker succeeds.
                            check_worker()?;
                            output.flush()?;
                            check_worker()?;
                        } else {
                            copy_checked(
                                entry,
                                &mut input,
                                io::sink(),
                                &mut buffer,
                                check_worker,
                                advance,
                            )?;
                        }
                    }
                })();
                let failed = result.is_err();
                // Queue the error before asking peers to stop so their cancellation cannot mask it.
                let _ = finished.send(result);
                if failed {
                    stop.store(true, Relaxed);
                }
            });
        }
        drop(finished);
        let mut outcome = Ok(());
        let mut last = 0;
        loop {
            match results.recv_timeout(Duration::from_millis(25)) {
                Ok(result) => outcome = outcome.and(result),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            let done = bytes.load(Relaxed);
            if outcome.is_ok() && done > last {
                last = done;
                progress(current.load(Relaxed), done);
            }
        }
        outcome
    })?;
    Ok(stage.map_or_else(Vec::new, |stage| {
        items
            .iter()
            .map(|entry| staged_path(stage, entry, archive.single))
            .collect()
    }))
}
