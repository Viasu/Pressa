#[cfg(not(windows))]
fn main() {
    std::process::exit(4);
}

#[cfg(windows)]
#[path = "reader/windows.rs"]
mod windows;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    match windows::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e:#}");
            std::process::ExitCode::from(pinezip::Status::classify(&e) as u8)
        }
    }
}
