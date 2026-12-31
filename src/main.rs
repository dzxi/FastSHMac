#[cfg(windows)]
include!("windows.rs");

#[cfg(unix)]
mod unix;

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    unix::main()
}

// Compile the upstream platform-independent regression suites on Unix too.
#[cfg(all(unix, test))]
#[allow(dead_code)]
mod args;
#[cfg(all(unix, test))]
#[allow(dead_code)]
mod diff;
