//! The command line: the same options and messages as the Python version.
use crate::{catalog, engine, sys, tui};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Mutex;

const USAGE: &str = "usage: cleanmaster [-h] [--dry-run] [--report] [--root ROOT] [--mode {1,2,3,4,5}]";
const HELP: &str = "
Cleanmaster_1: find and remove what clogs up a Linux PC. Run without arguments for the interface.

options:
  -h, --help          show this help message and exit
  --dry-run           go through everything but change nothing
  --report            print what could be cleaned and exit
  --root ROOT         folder for tabs 2 to 6
  --mode {1,2,3,4,5}  risk mode to start in (default 3)";

#[derive(Debug, Default, PartialEq)]
pub struct Args {
    pub help: bool,
    pub dry_run: bool,
    pub report: bool,
    pub root: Option<PathBuf>,
    pub mode: usize,
}

/// Accepts `--root X`, `--root=X` and unambiguous short forms such as `--rep`, like argparse.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Args, String> {
    use std::os::unix::ffi::OsStrExt;
    let mut a = Args { mode: 3, ..Args::default() };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let bytes = arg.as_bytes();
        let (flag, value) = match bytes.iter().position(|&b| b == b'=') {
            Some(n) if bytes.starts_with(b"--") => (&bytes[..n], Some(OsStr::from_bytes(&bytes[n + 1..]).to_os_string())),
            _ => (bytes, None),
        };
        let all = ["--help", "--dry-run", "--report", "--root", "--mode"];
        let fits: Vec<&str> = match all.iter().find(|f| f.as_bytes() == flag) {
            Some(exact) => vec![exact],
            None if flag == b"-h" => vec!["--help"],
            None if flag.len() > 2 && flag.starts_with(b"--") => all.into_iter().filter(|f| f.as_bytes().starts_with(flag)).collect(),
            None => vec![],
        };
        let [name] = fits[..] else {
            let arg = engine::show(&arg);
            return Err(if fits.is_empty() { format!("unrecognized arguments: {arg}") }
                       else { format!("ambiguous option: {arg} could match {}", fits.join(", ")) });
        };
        if matches!(name, "--root" | "--mode") {
            let value = value.or_else(|| args.next().filter(|v| !v.as_bytes().starts_with(b"-")))
                .ok_or(format!("argument {name}: expected one argument"))?;
            if name == "--root" {
                a.root = Some(value.into());
            } else {
                let v = value.to_string_lossy();
                a.mode = v.trim().parse().map_err(|_| format!("argument --mode: invalid int value: '{v}'"))?;
                if !(1..=5).contains(&a.mode) {
                    return Err(format!("argument --mode: invalid choice: {} (choose from 1, 2, 3, 4, 5)", a.mode));
                }
            }
            continue;
        }
        if value.is_some() {
            return Err(format!("argument {name}: ignored explicit argument"));
        }
        match name {
            "--help" => a.help = true,
            "--dry-run" => a.dry_run = true,
            _ => a.report = true,
        }
    }
    Ok(a)
}

pub fn main() -> i32 {
    let a = match parse(std::env::args_os().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{USAGE}\ncleanmaster: error: {e}");
            return 2;
        }
    };
    if a.help {
        say!("{USAGE}\n{HELP}");
        return 0;
    }
    if sys::uid() == 0 {
        eprintln!("Run this as yourself, without sudo. It asks for your password only for the steps that need it.");
        return 1;
    }
    if !engine::home().is_absolute() {
        eprintln!("Cannot tell where your home folder is.");
        return 1;
    }
    if a.report {
        let items = Mutex::new(vec![]);
        let result = catalog::scan(&|i| items.lock().unwrap().push(i));
        let text = catalog::report(&mut items.into_inner().unwrap(), a.mode);
        let _ = std::io::Write::write_all(&mut std::io::stdout(), text.as_bytes());
        if let Err(e) = result {
            eprintln!("Scan problem: {e}");
            return 1;
        }
        return 0;
    }
    let given = a.root.unwrap_or_else(|| engine::home().into());
    let root = engine::realpath(&given).unwrap_or_default();
    if !root.is_dir() {
        eprintln!("{} is not a folder", engine::show(&given));
        return 1;
    }
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        eprintln!("The interface needs a terminal. Use --report to print a list.");
        return 1;
    }
    let mut app = tui::App::idle(&root, a.dry_run);
    app.mode = a.mode;
    if let Err(e) = app.run() {
        eprintln!("The terminal cannot be used: {e}");
        return 1;
    }
    0
}
