//! Non-auto-executing self-extracting (SFX) stub binary for PineZip.
//! Always extracts only; NEVER executes any extracted file.

use anyhow::Result;
use pinezip::{Archive, Status};
use std::{path::Path, process::ExitCode};

fn print_usage() {
    eprintln!("用法：pinezip-sfx [--list | --test | --extract <DIR> | -o <DIR>]");
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let exe = std::env::current_exe()?;

    match args.as_slice() {
        [] => {
            if let Some(dir) = rfd::FileDialog::new()
                .set_title("Pressa 自解压 · 选择解压目录（不会自动运行内容）")
                .pick_folder()
            {
                let mut z = Archive::open(&exe, "auto")?;
                z.run(Some(&dir), |_| {})?;
                if let Some(out) = z.last_output() {
                    println!("{}", out.display());
                } else {
                    println!("{}", dir.display());
                }
            }
            Ok(())
        }
        [flag] if flag == "--list" => {
            let z = Archive::open(&exe, "auto")?;
            for entry in z.items().iter() {
                if entry.dir {
                    println!("{}/", entry.name);
                } else {
                    println!("{}\t{}", entry.size, entry.name);
                }
            }
            Ok(())
        }
        [flag] if flag == "--test" => {
            let mut z = Archive::open(&exe, "auto")?;
            z.run(None, |_| {})?;
            println!("OK");
            Ok(())
        }
        [flag, dir] if flag == "--extract" || flag == "-o" => {
            let target = Path::new(dir);
            let mut z = Archive::open(&exe, "auto")?;
            z.run(Some(target), |_| {})?;
            if let Some(out) = z.last_output() {
                println!("{}", out.display());
            } else {
                println!("{}", target.display());
            }
            Ok(())
        }
        _ => Err(anyhow::anyhow!("未知参数").context(Status::Input)),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if let Some(status) = err.downcast_ref::<Status>()
                && *status == Status::Input
            {
                print_usage();
                return ExitCode::from(2);
            }
            eprintln!("{err:#}");
            ExitCode::from(Status::classify(&err) as u8)
        }
    }
}
