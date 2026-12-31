use anyhow::{Context, Result, ensure};
use pinezip::*;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

const USAGE: &str = "bz [--json] [--password-stdin | --use-saved] [--timeout-ms N] [--reserve-bytes N] [--threads N (ZIP t/x)] [--name-encoding utf-8|gbk|big5|shift_jis|euc-kr] [--on-conflict reject|rename] [--scan off|required] [--scan-timeout-ms N] [--encoding INDEX=MODE]... formats | a OUT SOURCE [THREADS [COMMENT]] | tb ARCHIVE... | l/t ARCHIVE [ENC] | x ARCHIVE PARENT [ENC] | p ARCHIVE INDEX [ENC] | hash ARCHIVE [INDEX] [ENC] | edit ARCHIVE [--rm INDEX]... [--rename INDEX=NEW_NAME]... [--replace INDEX=SOURCE]... [--add SOURCE]... [--add-as SOURCE TARGET]... [--comment TEXT] | split [--native] ARCHIVE NEW_DIR BYTES | join [--native] PARTS_DIR_OR_PART OUTPUT | repair ZIP NEW_ZIP | remember ARCHIVE | forget ARCHIVE | backup-key ARCHIVE NEW_BACKUP | restore-key ARCHIVE BACKUP | shell status | install [--flat] [--commands C1,C2] [--extensions E1,E2] | uninstall | dispatch ACTION PATH...";

fn emit(mut event: Value) {
    event["version"] = json!(1);
    eprintln!("{event}");
}

fn main() -> ExitCode {
    let mut args: Vec<_> = std::env::args().skip(1).collect();
    let json_mode = args.first().is_some_and(|a| a == "--json");
    if json_mode {
        args.remove(0);
    }
    #[cfg(windows)]
    if let Err(e) = recover_reader_profiles() {
        if json_mode {
            emit(json!({"event":"warning","message":format!("读取器配置清理待重试: {e}")}));
        } else {
            eprintln!("读取器配置清理待重试: {e}");
        }
    }
    #[cfg(windows)]
    if let Err(e) = pinezip::export::recover() {
        if json_mode {
            emit(json!({"event":"warning","message":format!("暂存清理待重试: {e}")}));
        } else {
            eprintln!("暂存清理待重试: {e}");
        }
    }
    let result = execute(&args, json_mode);
    let (status, error) = match result {
        Ok(()) => (Status::Success, None),
        Err(e) => (Status::classify(&e), Some(format!("{e:#}"))),
    };
    if json_mode {
        emit(
            json!({"event":"result","code":status as u8,"status":status.to_string(),"error":error}),
        );
    } else if let Some(msg) = error {
        eprintln!("ERROR {msg}");
    }
    ExitCode::from(status as u8)
}

fn read_password() -> Result<zeroize::Zeroizing<Vec<u8>>> {
    use std::io::{IsTerminal, Read};
    let stdin = std::io::stdin();
    ensure!(
        !stdin.is_terminal(),
        "--password-stdin requires redirected input"
    );
    let mut secret = zeroize::Zeroizing::new(Vec::with_capacity(1025));
    for byte in stdin.lock().bytes().take(1026) {
        let b = byte?;
        if b == b'\n' {
            break;
        }
        ensure!(secret.len() < 1025, Status::Input);
        secret.push(b);
    }
    if secret.last() == Some(&b'\r') {
        secret.pop();
    }
    ensure!(
        (1..=1024).contains(&secret.len()) && !secret.contains(&0) && !secret.contains(&b'\r'),
        Status::Input
    );
    Ok(secret)
}

fn execute(mut args: &[String], machine: bool) -> Result<()> {
    let mut overrides = HashMap::new();
    let mut options = RunOptions::default();
    let mut use_saved = false;
    let mut password_stdin = false;
    let mut reserve_set = false;
    let mut extract_threads = None;
    let mut conflict_set = false;
    let mut scan_mode: Option<bool> = None;
    let mut scan_timeout_ms: Option<u64> = None;
    let mut name_encoding: Option<ZipNameEncoding> = None;
    while let Some(flag) = args.first().map(String::as_str) {
        match flag {
            "--use-saved" if cfg!(windows) && !password_stdin && !use_saved => {
                use_saved = true;
                args = &args[1..];
                continue;
            }
            "--password-stdin" if !password_stdin && !use_saved => {
                password_stdin = true;
                args = &args[1..];
                continue;
            }
            "--timeout-ms" if options.timeout.is_none() => {
                options.timeout = Some(std::time::Duration::from_millis(
                    args.get(1).context(USAGE)?.parse()?,
                ))
            }
            "--reserve-bytes" if !reserve_set => {
                options.reserve_bytes = args.get(1).context(USAGE)?.parse()?;
                reserve_set = true;
            }
            "--threads" if extract_threads.is_none() => {
                let threads = args.get(1).context(USAGE)?.parse::<usize>()?;
                ensure!((1..=64).contains(&threads), "threads must be 1..64");
                extract_threads = Some(threads);
            }
            "--on-conflict" if !conflict_set => {
                options.conflict = match args.get(1).context(USAGE)?.as_str() {
                    "reject" => ConflictPolicy::Reject,
                    "rename" => ConflictPolicy::AutoRename,
                    _ => anyhow::bail!(USAGE),
                };
                conflict_set = true;
            }
            "--scan" if scan_mode.is_none() => {
                scan_mode = Some(match args.get(1).context(USAGE)?.as_str() {
                    "off" => false,
                    "required" => true,
                    _ => anyhow::bail!(USAGE),
                });
            }
            "--scan-timeout-ms" if scan_timeout_ms.is_none() => {
                let ms: u64 = args.get(1).context(USAGE)?.parse()?;
                ensure!(ms > 0, "--scan-timeout-ms must be > 0");
                scan_timeout_ms = Some(ms);
            }
            "--name-encoding" if name_encoding.is_none() => {
                let mode = args.get(1).context(USAGE)?;
                name_encoding = Some(ZipNameEncoding::from_mode(mode)?);
            }
            "--encoding" => {
                let (index, mode) = args.get(1).and_then(|s| s.split_once('=')).context(USAGE)?;
                ensure!(
                    overrides
                        .insert(index.parse::<usize>()?, mode.to_owned())
                        .is_none(),
                    "duplicate encoding override"
                );
            }
            _ => break,
        }
        args = &args[2..];
    }
    let cmd = args.first().context(USAGE)?.as_str();
    ensure!(
        extract_threads.is_none() || matches!(cmd, "t" | "x"),
        "--threads 仅用于 ZIP 测试或解压"
    );
    ensure!(!conflict_set || cmd == "x", "--on-conflict 仅用于解压 (x)");
    ensure!(
        scan_mode.is_none() || matches!(cmd, "x" | "t" | "tb"),
        "--scan 仅用于 x、t 或 tb"
    );
    ensure!(
        scan_timeout_ms.is_none() || scan_mode == Some(true),
        "--scan-timeout-ms 仅在 --scan required 时有效"
    );
    ensure!(
        name_encoding.is_none() || cmd == "a",
        "--name-encoding 仅用于创建压缩包 (a)"
    );
    let scanner_box = if scan_mode == Some(true) {
        let timeout = scan_timeout_ms
            .map(std::time::Duration::from_millis)
            .unwrap_or(pinezip::scanner::DefenderScanner::DEFAULT_TIMEOUT);
        Some(pinezip::scanner::default_scanner(timeout)?)
    } else {
        None
    };
    if let Some(s) = &scanner_box {
        options.scan = Scan::Required(Some(s.as_ref()));
    }
    if cmd == "formats" {
        ensure!(
            !password_stdin
                && !use_saved
                && args.len() == 1
                && overrides.is_empty()
                && !reserve_set
                && options.timeout.is_none(),
            USAGE
        );
        for c in FORMATS {
            if machine {
                emit(
                    json!({"event":"format","format":c.name,"extensions":c.suffixes,"read":true,"write":!c.format.read_only(),"single_file":c.single_file,"sequential":c.sequential}),
                );
            } else {
                println!(
                    "{}\t{}\t{}\t{}",
                    c.name,
                    c.suffixes.join(", "),
                    if c.format.read_only() {
                        "只读"
                    } else {
                        "读写"
                    },
                    if c.single_file {
                        "单文件"
                    } else {
                        "文件及目录"
                    }
                );
            }
        }
        return Ok(());
    }
    #[cfg(windows)]
    if cmd == "shell" {
        ensure!(
            !password_stdin
                && !use_saved
                && overrides.is_empty()
                && !reserve_set
                && options.timeout.is_none(),
            USAGE
        );
        let sub = args.get(1).context(USAGE)?.as_str();
        match sub {
            "status" => {
                ensure!(args.len() == 2, USAGE);
                let st = shell::status();
                let payload = json!({
                    "installed": st.installed,
                    "registered_keys": st.registered_keys,
                    "cascaded": st.config.cascaded,
                    "commands": st.config.commands.iter().map(|c| c.id()).collect::<Vec<_>>(),
                    "extensions": st.config.extensions,
                });
                if machine {
                    emit(json!({"event":"shell_status","status":payload}));
                } else {
                    println!("{}", serde_json::to_string_pretty(&payload)?);
                }
                return Ok(());
            }
            "install" => {
                let mut config = shell::ShellConfig::default();
                let mut i = 2;
                while i < args.len() {
                    match args[i].as_str() {
                        "--flat" => {
                            config.cascaded = false;
                            i += 1;
                        }
                        "--commands" => {
                            let val = args.get(i + 1).context(USAGE)?;
                            let mut cmds = Vec::new();
                            for part in val.split(',') {
                                let id = part.trim();
                                cmds.push(
                                    shell::ShellCommand::from_id(id)
                                        .with_context(|| format!("未知右键菜单命令: {id}"))?,
                                );
                            }
                            config.commands = cmds;
                            i += 2;
                        }
                        "--extensions" => {
                            let val = args.get(i + 1).context(USAGE)?;
                            config.extensions = val
                                .split(',')
                                .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                                .filter(|s| !s.is_empty())
                                .collect();
                            i += 2;
                        }
                        _ => anyhow::bail!(USAGE),
                    }
                }
                let exe = std::env::current_exe()?
                    .parent()
                    .context("无法确定程序目录")?
                    .join("pinezip.exe");
                let count = shell::install(&config, &exe)?;
                if machine {
                    emit(
                        json!({"event":"shell_install","registered_keys":count,"cascaded":config.cascaded}),
                    );
                } else {
                    println!("已注册 {count} 个右键菜单键");
                }
                return Ok(());
            }
            "uninstall" => {
                ensure!(args.len() == 2, USAGE);
                shell::uninstall()?;
                if machine {
                    emit(json!({"event":"shell_uninstall"}));
                } else {
                    println!("已卸载右键菜单");
                }
                return Ok(());
            }
            "dispatch" => {
                ensure!(args.len() >= 4, USAGE);
                let action = shell::ShellCommand::from_id(&args[2])
                    .with_context(|| format!("未知右键菜单动作: {}", args[2]))?;
                let mut valid = Vec::new();
                let mut skipped = Vec::new();
                for raw in &args[3..] {
                    let p = Path::new(raw);
                    match shell::validate_path(p) {
                        Ok(canon) => valid.push(canon),
                        Err(e) => skipped.push((p.to_path_buf(), format!("{e:#}"))),
                    }
                }
                let cancel = Arc::new(AtomicBool::new(false));
                let results = shell::dispatch_batch(action, &valid, &cancel)?;
                if machine {
                    for (p, r) in &results {
                        match r {
                            Ok(msg) => {
                                emit(json!({"event":"shell_item","path":p,"ok":true,"message":msg}))
                            }
                            Err(e) => emit(
                                json!({"event":"shell_item","path":p,"ok":false,"error":format!("{e:#}")}),
                            ),
                        }
                    }
                    for (p, reason) in &skipped {
                        emit(json!({"event":"shell_skipped","path":p,"reason":reason}));
                    }
                } else {
                    for (p, r) in &results {
                        match r {
                            Ok(msg) => println!("OK {}: {msg}", p.display()),
                            Err(e) => eprintln!("ERR {}: {e:#}", p.display()),
                        }
                    }
                    for (p, reason) in &skipped {
                        eprintln!("SKIP {}: {reason}", p.display());
                    }
                }
                return Ok(());
            }
            _ => anyhow::bail!(USAGE),
        }
    }
    let mut native_volumes = false;
    let split_join_args: Vec<String>;
    let args: &[String] =
        if matches!(cmd, "split" | "join") && args.get(1).is_some_and(|a| a == "--native") {
            native_volumes = true;
            let mut v = vec![args[0].clone()];
            v.extend_from_slice(&args[2..]);
            split_join_args = v;
            &split_join_args
        } else {
            args
        };
    let path = Path::new(args.get(1).context(USAGE)?);
    let count = args.len();
    ensure!(!reserve_set || matches!(cmd, "x" | "edit"), USAGE);
    ensure!(
        options.timeout.is_none() || matches!(cmd, "t" | "tb" | "x" | "edit"),
        USAGE
    );
    ensure!(
        match cmd {
            "a" => overrides.is_empty() && (3..=5).contains(&count),
            "tb" => overrides.is_empty(),
            "edit" => count >= 2 && overrides.is_empty(),
            "split" => count == 4 && overrides.is_empty(),
            "join" | "repair" => count == 3 && overrides.is_empty(),
            "remember" => cfg!(windows) && count == 2 && password_stdin && overrides.is_empty(),
            "forget" => cfg!(windows) && count == 2 && overrides.is_empty(),
            "backup-key" | "restore-key" => {
                cfg!(windows) && count == 3 && password_stdin && overrides.is_empty()
            }
            "l" | "t" => count <= 3,
            "hash" => (2..=4).contains(&count),
            "x" | "p" => (3..=4).contains(&count),
            _ => false,
        },
        USAGE
    );
    ensure!(
        !password_stdin
            || matches!(
                cmd,
                "a" | "t" | "x" | "l" | "hash" | "remember" | "backup-key" | "restore-key"
            ),
        USAGE
    );
    ensure!(!use_saved || matches!(cmd, "t" | "x" | "l" | "hash"), USAGE);
    let password = password_stdin.then(read_password).transpose()?;
    let secret = password.as_ref().map(|p| p.as_slice());
    if machine {
        emit(json!({"event":"start","command":cmd,"archive":path}));
    }

    let cancel = Arc::new(AtomicBool::new(false));
    {
        let flag = cancel.clone();
        ctrlc::set_handler(move || flag.store(true, Ordering::Relaxed)).context(Status::Io)?;
    }
    match cmd {
        "split" => {
            let bytes = args[3].parse()?;
            if native_volumes {
                let set = native_volumes::split_native(path, Path::new(&args[2]), bytes, &cancel)?;
                if machine {
                    emit(
                        json!({"event":"split_native","kind":format!("{:?}", set.kind),"parts":set.parts,"total_bytes":set.total_bytes}),
                    );
                }
                return Ok(());
            }
            return volumes::split(path, Path::new(&args[2]), bytes, &cancel);
        }
        "join" => {
            if native_volumes {
                let kind = native_volumes::join_native(path, Path::new(&args[2]), &cancel)?;
                if machine {
                    emit(
                        json!({"event":"join_native","kind":format!("{:?}", kind),"output":args[2]}),
                    );
                }
                return Ok(());
            }
            return volumes::join(path, Path::new(&args[2]), &cancel);
        }
        "repair" => {
            let report = repair::repair(path, Path::new(&args[2]), &cancel)?;
            if machine {
                emit(json!({"event":"repair","report":report}));
            } else {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            return Ok(());
        }
        #[cfg(windows)]
        "remember" => return credentials::save(path, secret.context(USAGE)?, &cancel),
        #[cfg(windows)]
        "forget" => return credentials::forget(path, &cancel),
        #[cfg(windows)]
        "backup-key" => {
            return credentials::export_backup(
                path,
                Path::new(&args[2]),
                secret.context(USAGE)?,
                &cancel,
            );
        }
        #[cfg(windows)]
        "restore-key" => {
            return credentials::restore_backup(
                path,
                Path::new(&args[2]),
                secret.context(USAGE)?,
                &cancel,
            );
        }
        _ => {}
    }
    if cmd == "a" {
        let format = Format::for_output(path)?;
        ensure!(
            matches!(format, Format::Zip | Format::Zipx | Format::Sfx)
                || (format == Format::SevenZip && args.len() <= 4)
                || args.len() == 3,
            "只有 ZIP、ZIPX 和 SFX EXE 支持注释参数，仅 ZIP、ZIPX、SFX EXE 和 7Z 支持线程参数"
        );
        let threads = match args.get(3) {
            Some(n) => n.parse()?,
            None => std::thread::available_parallelism()?.get().min(16),
        };
        return pack_with_options(
            path,
            Path::new(&args[2]),
            threads,
            args.get(4).map(String::as_str).unwrap_or(""),
            name_encoding.unwrap_or(ZipNameEncoding::Utf8),
            &cancel,
            secret,
        );
    }
    if cmd == "edit" {
        let archive = Archive::open_cancellable(path, "auto", &HashMap::new(), &cancel)?;
        let items = archive.items().clone();
        let mut changes = zip_edit::ZipChangeSet::default();
        let mut i = 2;
        while i < args.len() {
            match args[i].as_str() {
                "--rm" => {
                    let idx: usize = args.get(i + 1).context(USAGE)?.parse()?;
                    ensure!(idx < items.len(), "删除索引越界: {idx}");
                    changes.mark_delete_entry(&items, idx);
                    i += 2;
                }
                "--rename" => {
                    let spec = args.get(i + 1).context(USAGE)?;
                    let (idx_str, new_name) = spec.split_once('=').context(USAGE)?;
                    let idx: usize = idx_str.parse()?;
                    changes.set_rename_entry(&items, idx, new_name)?;
                    i += 2;
                }
                "--replace" => {
                    let spec = args.get(i + 1).context(USAGE)?;
                    let (idx_str, src_str) = spec.split_once('=').context(USAGE)?;
                    let idx: usize = idx_str.parse()?;
                    changes.set_replace_entry(&items, idx, PathBuf::from(src_str))?;
                    i += 2;
                }
                "--add" => {
                    let src = Path::new(args.get(i + 1).context(USAGE)?);
                    let target = src
                        .file_name()
                        .and_then(|s| s.to_str())
                        .context("待添加路径缺少有效文件名")?;
                    changes.add_path(src.to_path_buf(), target)?;
                    i += 2;
                }
                "--add-as" => {
                    let src = Path::new(args.get(i + 1).context(USAGE)?);
                    let target = args.get(i + 2).context(USAGE)?;
                    changes.add_path(src.to_path_buf(), target.as_str())?;
                    i += 3;
                }
                "--comment" => {
                    let text = args.get(i + 1).context(USAGE)?;
                    changes.comment = Some(text.clone());
                    i += 2;
                }
                _ => anyhow::bail!(USAGE),
            }
        }
        let (_archive, result) = zip_edit::apply(
            Box::new(archive),
            &changes,
            "auto",
            &HashMap::new(),
            &cancel,
            &options,
        );
        let summary = result?;
        if machine {
            emit(json!({
                "event": "edit",
                "archive": path,
                "copied_raw": summary.copied_raw,
                "reencoded_renamed": summary.reencoded_renamed,
                "replaced": summary.replaced,
                "deleted": summary.deleted,
                "renamed": summary.renamed,
                "added": summary.added,
                "comment_updated": summary.comment_updated,
            }));
        } else {
            println!(
                "OK {} (raw={}, reencoded={}, replaced={}, deleted={}, renamed={}, added={}, comment_updated={})",
                path.display(),
                summary.copied_raw,
                summary.reencoded_renamed,
                summary.replaced,
                summary.deleted,
                summary.renamed,
                summary.added,
                summary.comment_updated,
            );
        }
        return Ok(());
    }
    if cmd == "tb" {
        let mut first = None;
        for p in &args[1..] {
            if cancel.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            let result = Archive::open_cancellable(Path::new(p), "auto", &HashMap::new(), &cancel)
                .and_then(|mut z| z.run_with(None, &cancel, &options, |_| {}));
            let status = result
                .as_ref()
                .err()
                .map(Status::classify)
                .unwrap_or(Status::Success);
            if machine {
                emit(
                    json!({"event":"archive","archive":p,"code":status as u8,"status":status.to_string(),"error":result.as_ref().err().map(|e|format!("{e:#}"))}),
                );
            } else {
                match &result {
                    Ok(()) => println!("OK {p}"),
                    Err(e) => eprintln!("ERROR {p}: {e:#}"),
                }
            }
            if let Err(e) = result {
                if status == Status::Cancelled {
                    return Err(e);
                }
                first.get_or_insert(e);
            }
        }
        return first.map_or(Ok(()), Err);
    }
    let (hash_only, mode) = if cmd == "hash" {
        match args.get(2).map(String::as_str) {
            None => (None, "auto"),
            Some(arg2) => {
                if let Ok(idx) = arg2.parse::<usize>() {
                    (Some(idx), args.get(3).map(String::as_str).unwrap_or("auto"))
                } else {
                    ensure!(args.len() == 3, USAGE);
                    (None, arg2)
                }
            }
        }
    } else {
        (
            None,
            args.get(if matches!(cmd, "p" | "x") { 3 } else { 2 })
                .map(String::as_str)
                .unwrap_or("auto"),
        )
    };
    #[cfg(windows)]
    let saved = use_saved
        .then(|| credentials::load(path, &cancel))
        .transpose()?;
    #[cfg(windows)]
    let secret = secret.or_else(|| saved.as_ref().map(credentials::Saved::secret));
    let mut z = Archive::open_with_7z_password(path, mode, &overrides, &cancel, secret)?;
    #[cfg(windows)]
    if let Some(binding) = &saved {
        binding.check(&z)?;
    }
    ensure!(
        cmd != "l"
            || secret.is_none()
            || matches!(
                z.format(),
                Format::SevenZip | Format::TarPze | Format::TarGzPze
            ),
        USAGE
    );
    let secret = secret.filter(|_| {
        !matches!(
            z.format(),
            Format::SevenZip | Format::TarPze | Format::TarGzPze
        )
    });
    if machine {
        emit(
            json!({"event":"plan","format":z.format().capability().name,"root":z.root(),"entries":z.items().len(),"comment":z.comment()}),
        );
    }
    match cmd {
        "l" => {
            if !machine {
                println!("→ {}\nFormat: {}", z.root(), z.format().capability().name);
                if z.format() == Format::Zip {
                    println!("Comment: {}", z.comment());
                }
            }
            for (i, e) in z.items().iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Cancelled.into());
                }
                if machine {
                    emit(
                        json!({"event":"entry","index":i,"zip_method":e.zip_method,"name":e.name,"encoding":e.enc,"size":e.size,"directory":e.dir,"crc32":format!("{:08X}",e.crc)}),
                    );
                } else {
                    if let Some(method) = e.zip_method
                        && !matches!(method, 0 | 8 | 14 | 93 | 95 | 99)
                    {
                        eprintln!("条目 {i} 仅可列出，暂不支持 ZIP 方法 {method}");
                    }
                    println!("{i}\t{}\t{}\t{}\t{:08X}", e.size, e.enc, e.name, e.crc);
                }
            }
        }
        "p" => std::io::stdout().write_all(&z.preview_cancellable(args[2].parse()?, &cancel)?)?,
        "hash" => {
            let list = z.checksums(hash_only, &cancel, secret)?;
            for item in list {
                if machine {
                    emit(json!({
                        "event": "checksum",
                        "index": item.index,
                        "name": item.name,
                        "size": item.size,
                        "directory": item.dir,
                        "crc32": format!("{:08X}", item.crc32),
                        "sha256": item.sha256,
                    }));
                } else {
                    println!(
                        "{}\t{}\t{:08X}\t{}\t{}",
                        item.index, item.size, item.crc32, item.sha256, item.name
                    );
                }
            }
        }
        _ => {
            ensure!(
                extract_threads.is_none() || z.format() == Format::Zip,
                "--threads 仅用于 ZIP 测试或解压"
            );
            z.run_with_zip_threads(
                (cmd == "x").then(|| Path::new(&args[2])),
                &cancel,
                &options,
                secret,
                extract_threads.unwrap_or(1),
                |s| {
                    if machine {
                        emit(json!({"event":"progress","index":s.index,"name":s.name,"bytes":s.bytes,"total":s.total,"bytes_per_second":s.bytes_per_second,"eta_seconds":s.eta_seconds}));
                    } else {
                        eprintln!("{s}");
                    }
                },
            )?;
            if cmd == "x"
                && let Some(out) = z.last_output()
            {
                if machine {
                    emit(json!({"event":"extracted","output":out}));
                } else if out.file_name().and_then(|s| s.to_str()) != Some(z.root()) {
                    eprintln!("已解压到 {}", out.display());
                }
            }
            if cmd == "x" && z.motw_unsupported() {
                if machine {
                    emit(
                        json!({"event":"warning","message":"目标卷不支持数据流，未写入安全区域标记"}),
                    );
                } else {
                    eprintln!("WARNING 目标卷不支持数据流，未写入安全区域标记");
                }
            }
        }
    }
    Ok(())
}
