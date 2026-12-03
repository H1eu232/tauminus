// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The shells This computer offers a new terminal (spec 7.2-R2): the one a
//! terminal starts by default, then each known shell found on `PATH`. The
//! inventory of M3-04 replaces this list. Nothing is run to find a shell:
//! an executable file of its name in a `PATH` folder counts. Folders that
//! are not absolute are skipped, so a shell is never found in whatever
//! folder the app was started from.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use portable_pty::CommandBuilder;
use tauminus_app::ports::{FoundShell, ShellFinder};

/// Shells by the file name a user knows them by, in the order listed.
#[cfg(unix)]
const KNOWN: &[&str] = &[
    "bash", "zsh", "fish", "nu", "pwsh", "ksh", "tcsh", "dash", "sh",
];
#[cfg(windows)]
const KNOWN: &[&str] = &["pwsh.exe", "powershell.exe", "cmd.exe", "nu.exe"];

/// Finds This computer's shells on `PATH`, with the default shell first.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeShellFinder;

impl ShellFinder for NativeShellFinder {
    /// O(k * d) file checks for k known shells and d `PATH` folders.
    fn shells(&self) -> Vec<FoundShell> {
        // The program `CommandBuilder::new_default_prog` starts: `$SHELL`
        // or the passwd entry on Unix, `%ComSpec%` on Windows.
        let default = PathBuf::from(CommandBuilder::new_default_prog().get_shell());
        shells_in(std::env::var_os("PATH").as_deref(), &default, is_program)
    }
}

/// The default shell, then each known shell found in a folder of `path`,
/// first folder first. A shell with the default's name is the default.
fn shells_in(
    path: Option<&OsStr>,
    default: &Path,
    runs: impl Fn(&Path) -> bool,
) -> Vec<FoundShell> {
    let mut found: Vec<FoundShell> = shell(default, true).into_iter().collect();
    let folders: Vec<PathBuf> = path
        .map(|path| {
            std::env::split_paths(path)
                .filter(|folder| folder.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    for known in KNOWN {
        let name = name_of(Path::new(known));
        if found.iter().any(|shell| shell.name == name) {
            continue;
        }
        let at = folders
            .iter()
            .map(|folder| folder.join(known))
            .find(|at| runs(at));
        if let Some(listed) = at.as_deref().and_then(|at| shell(at, false)) {
            found.push(listed);
        }
    }
    found
}

/// A shell at `path`, or `None` for a path the view cannot carry (not
/// UTF-8).
fn shell(path: &Path, default: bool) -> Option<FoundShell> {
    Some(FoundShell {
        path: path.to_str()?.to_owned(),
        name: name_of(path),
        default,
        args: login_args(),
    })
}

/// The file name without `.exe`, lower case on Windows where names ignore
/// case.
fn name_of(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    if cfg!(windows) {
        stem.to_ascii_lowercase()
    } else {
        stem
    }
}

/// A picked shell starts as a login shell, as the default shell does on
/// Unix; every shell listed there takes `-l`. Windows has no such mode.
fn login_args() -> Vec<String> {
    if cfg!(unix) {
        vec!["-l".to_owned()]
    } else {
        Vec::new()
    }
}

#[cfg(unix)]
fn is_program(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_program(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeSet;
    use std::ffi::OsString;

    use super::*;

    /// `PATH` of `folders`, where `programs` are the files that run.
    fn find(folders: &[&str], programs: &[&str], default: &str) -> Vec<(String, bool)> {
        let programs: BTreeSet<PathBuf> = programs.iter().map(PathBuf::from).collect();
        let path = std::env::join_paths(folders).unwrap_or_else(|_| OsString::new());
        shells_in(Some(&path), Path::new(default), |at| programs.contains(at))
            .into_iter()
            .map(|shell| (shell.path, shell.default))
            .collect()
    }

    #[test]
    fn lists_the_default_first_then_known_shells_in_path_order() {
        assert_eq!(
            find(
                &["/opt/bin", "/usr/bin", "/bin"],
                &[
                    "/bin/bash",
                    "/usr/bin/bash",
                    "/opt/bin/fish",
                    "/bin/sh",
                    "/bin/python3"
                ],
                "/bin/zsh",
            ),
            [
                ("/bin/zsh".to_owned(), true),
                // The first folder that has it wins.
                ("/usr/bin/bash".to_owned(), false),
                ("/opt/bin/fish".to_owned(), false),
                ("/bin/sh".to_owned(), false),
            ]
        );
    }

    #[test]
    fn the_default_is_listed_once_under_its_own_path() {
        assert_eq!(
            find(&["/usr/bin"], &["/usr/bin/zsh"], "/usr/local/bin/zsh"),
            [("/usr/local/bin/zsh".to_owned(), true)]
        );
    }

    #[test]
    fn a_relative_path_folder_is_never_searched() {
        assert_eq!(
            find(
                &[".", "bin", ""],
                &["./bash", "bin/bash", "bash"],
                "/bin/sh"
            ),
            [("/bin/sh".to_owned(), true)]
        );
    }

    #[test]
    fn picked_shells_start_as_login_shells() {
        let found = shells_in(None, Path::new("/bin/sh"), |_| false);
        assert_eq!(found[0].args, ["-l"]);
        assert_eq!(found[0].name, "sh");
    }

    #[test]
    fn the_real_default_shell_comes_first() {
        let found = NativeShellFinder.shells();
        assert!(
            found.first().is_some_and(|shell| shell.default),
            "{found:?}"
        );
        assert_eq!(found.iter().filter(|shell| shell.default).count(), 1);
    }
}
