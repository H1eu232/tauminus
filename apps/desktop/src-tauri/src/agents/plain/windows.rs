// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Starts a planned agent argv on a Windows host through `PowerShell`, which
//! reads every word as data.
//!
//! Each argument travels once, already quoted the way its target process
//! reads it, and never on a command line of its own:
//!
//! - On This computer each field is one environment variable of the
//!   `PowerShell` process, as it is, behind a one-character prefix that keeps
//!   an empty field from deleting its variable. The command line holds only
//!   the fixed script.
//! - Over SSH a non-PTY channel passes the JSON fields through a one-use
//!   Windows named pipe restricted to the SSH account. Only its name travels
//!   on either command line, so both requests fit cmd.exe.
//!
//! What remains is the limit of the process that receives the words: a
//! native executable's command line, or cmd.exe's for a batch launcher.
//! Every limit is checked before anything starts, and a refusal names sizes
//! only, never argument contents.
//!
//! cmd.exe cannot start in a network folder. There the script reads a
//! batch launcher's file and takes the first of these that applies:
//!
//! 1. When its text is the template npm's cmd-shim writes for a `node`
//!    script and a `node.exe` is beside it or on `PATH`, that `node.exe`
//!    starts with the script and the quoted words, in the folder.
//! 2. Any other batch launcher runs through the cmd.exe command line a
//!    drive letter uses, from a letter that maps the folder's share. A
//!    letter that maps the share already, the user's or one an earlier
//!    launch left, is used as it is, and the launch never removes it. Else
//!    the script maps the first free letter from `Z:` down itself, not
//!    saved in the profile, and starts cmd.exe in the folder through it.
//!    cmd.exe's limits on the words apply here and are checked only once
//!    this rule is chosen: a launcher (1) starts takes what a native
//!    executable takes.
//! 3. When no letter maps the share and the script can map none, the
//!    `.ps1` launcher of the same name runs instead if the execution policy
//!    runs scripts; else the launch is refused with a sentence that says
//!    why. Nothing has started at that point.
//!
//! Windows gives a mapping no identity of its own, so the script holds a
//! handle on the project folder through the letter it mapped, the folder
//! cmd.exe starts in, from right after the mapping until cmd.exe has
//! exited. The handle asks only to read attributes, so a share whose root
//! the user may not list gives it too. While that handle is open the
//! mapping cannot be removed without force, and a forced removal closes
//! every open on the share's connection, so a query on the handle fails
//! from then on, even once the letter maps the same share again. After
//! cmd.exe exits the script waits, still holding the handle and for two
//! seconds at most, until no other file is open through the letter, as
//! while a stopped process tree is still closing its files. Then it
//! queries the handle. When the query fails the letter is no longer the
//! one the script mapped, and stays. When it succeeds the script closes
//! the handle and at once removes the letter, never by force, so a file
//! open on it keeps it. That removal is the script's last use of the
//! letter: a refused one is not tried again, since once the handle is
//! closed nothing tells the script's mapping from a new one. Between the
//! close and the removal lie a few microseconds in which a forced removal
//! and a new mapping of the same letter would be taken for the script's.
//! `popd` is not used: Windows does not document how it removes the
//! letter, and a forced removal would close the user's files.
//!
//! On This computer a stop asks the script first, through a named pipe
//! only this account can open: the script ends cmd.exe's process tree,
//! then removes the letter as above. When the script is killed before
//! that, as a stop over SSH or one the script does not answer in time
//! does, the letter stays mapped, since no other process can tell it from
//! the user's, and the next launch from that share uses it by (2) instead
//! of mapping another.

use std::collections::hash_map::RandomState;
use std::fmt::Write as _;
use std::hash::{BuildHasher as _, Hasher as _};
use std::iter::repeat_n;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tauminus_agents::LaunchPlan;
use tauminus_app::PlainStaging;
use tauminus_app::ports::Terminator;
use tauminus_domain::agent_launch::{MAX_ARG_BYTES, MAX_ARGS};

use super::launch_error;
use crate::ipc::CommandError;

/// The longest command line `ProcessStartInfo` passes on .NET Framework
/// (32,699 characters), under `CreateProcessW`'s 32,767 with its NUL.
pub(super) const PROCESS_LINE: usize = 32_698;
/// The longest command cmd.exe runs.
pub(super) const CMD_LINE: usize = 8_191;
/// The longest value of one environment variable, in UTF-16 units.
pub(super) const ENV_VALUE: usize = 32_766;
/// Names the environment variables of a local launch.
const LAUNCH_PREFIX: &str = "TAUMINUS_LAUNCH_";
/// Room on a native command line for the executable's path and the words
/// the launch plan adds to the user's.
const PLAN_ROOM: usize = 8 * 1024;
/// Age at which the compatibility sweep removes files from older clients.
const STAGED_LIFETIME_MINUTES: u32 = 5;
/// Bound each wait for the other end of a launch pipe, including a stalled read.
const PIPE_TIMEOUT_MS: u32 = 30_000;
/// What npm's cmd-shim (6.0 to 8.0, npm 10 and 11) writes before the
/// path of a `node` script, relative to the launcher's folder. The
/// `node.exe` beside the launcher and the one on `PATH` share this text:
/// the launcher chooses between them when it runs. The template travels
/// with the launch fields, where the commands' size limit does not apply.
const SHIM_HEAD: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n)\r\n\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\";
/// What cmd-shim writes after the script's path.
const SHIM_TAIL: &str = "\" %*\r\n";
/// The characters a script path may hold: none that cmd.exe would expand,
/// and none that would end the quoted path or name another drive.
const SHIM_PATH: &str = r"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789\._-@+~ ";
/// The longest launcher read: the template and a long script path.
const SHIM_BYTES: usize = 4096;
/// The P/Invoke the script compiles to hold the project folder through
/// the letter it maps, to query that handle later, and to count the files
/// open through the letter. `Hold` opens the folder with
/// `FILE_READ_ATTRIBUTES` and `SYNCHRONIZE` only, the two rights
/// `CreateFileW` asks for on every open, every share mode, `OPEN_EXISTING`
/// and `FILE_FLAG_BACKUP_SEMANTICS`, which a directory handle needs, and
/// returns null when the open fails. It never asks for
/// `FILE_LIST_DIRECTORY`, and reaching the folder needs no right on the
/// share's root but traverse, which the bypass traverse checking privilege
/// grants every account by default. `Alive` reads the 40-byte
/// `FILE_BASIC_INFO`, which needs `FILE_READ_ATTRIBUTES` and nothing else.
/// `Opens` returns `ui1_refcount` of the letter's `USE_INFO_1`, the files
/// and folders open through it, or -1. C# 5 for `PowerShell` 5.1, on one
/// line, as a `PowerShell` string: it holds no `'`.
const DRIVE_API: &str = concat!(
    "[DllImport(\"kernel32.dll\", CharSet = CharSet.Unicode, SetLastError = true)] ",
    "private static extern Microsoft.Win32.SafeHandles.SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr security, uint disposition, uint flags, IntPtr template); ",
    "[DllImport(\"kernel32.dll\", SetLastError = true)] ",
    "private static extern bool GetFileInformationByHandleEx(Microsoft.Win32.SafeHandles.SafeFileHandle file, int type, byte[] information, int size); ",
    "[DllImport(\"netapi32.dll\", CharSet = CharSet.Unicode)] ",
    "private static extern int NetUseGetInfo(string server, string name, int level, out IntPtr information); ",
    "[DllImport(\"netapi32.dll\")] ",
    "private static extern int NetApiBufferFree(IntPtr information); ",
    "public static Microsoft.Win32.SafeHandles.SafeFileHandle Hold(string folder) { ",
    "Microsoft.Win32.SafeHandles.SafeFileHandle file = CreateFileW(folder, 0x100080, 7, IntPtr.Zero, 3, 0x02000000, IntPtr.Zero); ",
    "if (file.IsInvalid) { file.Dispose(); return null; } ",
    "return file; } ",
    "public static bool Alive(Microsoft.Win32.SafeHandles.SafeFileHandle file) { ",
    "return GetFileInformationByHandleEx(file, 0, new byte[40], 40); } ",
    "public static int Opens(string letter) { ",
    "IntPtr information; ",
    "if (NetUseGetInfo(null, letter, 1, out information) != 0) { return -1; } ",
    "try { return Marshal.ReadInt32(information, 3 * IntPtr.Size + 8); } ",
    "finally { NetApiBufferFree(information); } }",
);
/// The rights the stop pipe grants this account, and all its client asks
/// for: `FILE_WRITE_DATA`, then `FILE_READ_ATTRIBUTES` and `SYNCHRONIZE`,
/// which `CreateFileW` adds to every open. `GENERIC_WRITE` would also ask
/// for `FILE_APPEND_DATA`, which on a pipe is `FILE_CREATE_PIPE_INSTANCE`.
pub(super) const STOP_ACCESS: u32 = 0x0000_0002 | 0x0000_0080 | 0x0010_0000;
/// The refusal of a batch launcher in a network folder the script could
/// not map to a letter and that has no `.ps1` launcher the execution policy
/// runs. A `PowerShell` string: it holds no `'`.
const NO_DRIVE: &str = "The agent launcher is a .cmd or .bat file, and no drive letter could be mapped to this network folder to run it from. A .ps1 launcher of the same name runs instead only when the execution policy runs scripts. Free a drive letter, or open the project from a drive letter.";

// The arguments Settings accepts always fit a native executable: quoting
// at most doubles a word and adds two quotes and a space, and a UTF-8 text
// has at least as many bytes as UTF-16 units.
const _: () = assert!(2 * MAX_ARG_BYTES + 3 * MAX_ARGS + PLAN_ROOM <= PROCESS_LINE);

/// The `PowerShell` that starts the launch fields in `$p`. Errors print a
/// fixed sentence and the exception's message, never the fields. It
/// travels with the fields, so no command line carries its size.
const SCRIPT: &str = r#"try {
    if ($null -ne $p.folder) {
        Set-Location -LiteralPath $p.folder
        [Environment]::CurrentDirectory = (Get-Location).ProviderPath
    }
    foreach ($pair in $p.env) { [Environment]::SetEnvironmentVariable($pair[0], $pair[1], 'Process') }
    if ($p.mode -eq 'script') {
        $words = @($p.args)
        & $p.program @words
        exit $LASTEXITCODE
    }
    $program = $p.program
    $line = $p.line
    $folder = [Environment]::CurrentDirectory
    $cmd = [IO.Path]::Combine([Environment]::SystemDirectory, 'cmd.exe')
    $letter = ''
    $held = $null
    $stop = $null
    if ($p.mode -eq 'batch') { $program = $cmd }
    if ($p.mode -eq 'network') {
        $file = New-Object IO.FileInfo([IO.Path]::GetFullPath($program))
        $text = ''
        if ($file.Exists -and $file.Length -le SHIM_BYTES) { $text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($file.FullName)) }
        $rest = $text.Length - $p.head.Length - $p.tail.Length
        $target = ''
        if ($rest -gt 0 -and $text.StartsWith($p.head, 'Ordinal') -and $text.EndsWith($p.tail, 'Ordinal')) { $target = $text.Substring($p.head.Length, $rest) }
        $node = ''
        if ($target -and -not $target.Trim($p.safe.ToCharArray()) -and -not $target.StartsWith('\') -and -not $target.EndsWith('\')) {
            $dp0 = $file.DirectoryName.TrimEnd('\') + '\'
            $node = $dp0 + '\node.exe'
            if (-not [IO.File]::Exists($node)) {
                $node = ''
                $pathext = if ($env:PATHEXT) { $env:PATHEXT } else { '.COM;.EXE;.BAT;.CMD' }
                $extensions = @($pathext -split ';' | Where-Object { $_ -and $_ -ne '.js' })
                foreach ($dir in $env:PATH -split ';') {
                    $dir = $dir.Trim('"').TrimEnd('\')
                    foreach ($e in $extensions) { if (-not $node -and $dir -and [IO.File]::Exists("$dir\node$e")) { $node = "$dir\node$e" } }
                }
                if ([IO.Path]::GetExtension($node) -notin '.exe', '.com') { $node = '' }
            }
        }
        if ($node) {
            $program = $node
            $line = '"' + $dp0 + '\' + $target + '"'
            if ($p.line) { $line += ' ' + $p.line }
        } else {
            if ($p.refusal) {
                [Console]::Error.WriteLine($p.refusal)
                exit 1
            }
            $program = $cmd
            $line = $p.batch
            $share = [regex]::Match($folder, '^\\\\[^\\]+\\[^\\]+').Value
            $below = $folder.Substring($share.Length).TrimEnd('\') + '\'
            $drives = @()
            try {
                $network = New-Object -ComObject WScript.Network
                $drives = @($network.EnumNetworkDrives())
            } catch { }
            $reuse = ''
            for ($i = 0; $i + 1 -lt $drives.Count; $i += 2) {
                if (-not $reuse -and $drives[$i] -match '^[A-Z]:$' -and $drives[$i + 1] -eq $share -and [IO.Directory]::Exists($drives[$i] + $below)) { $reuse = $drives[$i] + $below }
            }
            if ($reuse) {
                $folder = $reuse
            } else {
                try { Add-Type -Namespace Tauminus -Name Drive -MemberDefinition 'DRIVE_API' } catch { }
                $used = [IO.Directory]::GetLogicalDrives()
                for ($c = 90; -not $letter -and $c -ge 68; $c--) {
                    $name = [string][char]$c + ':'
                    if ($used -notcontains ($name + '\')) {
                        try {
                            $network.MapNetworkDrive($name, $share, $false)
                            $letter = $name
                        } catch { }
                    }
                }
                if ($letter) {
                    $folder = $letter + $below
                    try { $held = [Tauminus.Drive]::Hold($folder) } catch { }
                } else {
                    $companion = [IO.Path]::ChangeExtension($p.program, '.ps1')
                    if ([IO.File]::Exists($companion) -and [string](Get-ExecutionPolicy) -notin 'Restricted', 'Undefined') {
                        $words = @($p.args)
                        & $companion @words
                        exit $LASTEXITCODE
                    }
                    [Console]::Error.WriteLine('NO_DRIVE')
                    exit 1
                }
                if ($p.stop) {
                    try {
                        $security = New-Object IO.Pipes.PipeSecurity
                        $security.AddAccessRule((New-Object IO.Pipes.PipeAccessRule([Security.Principal.WindowsIdentity]::GetCurrent().User, [IO.Pipes.PipeAccessRights] STOP_ACCESS, 'Allow')))
                        $stop = New-Object IO.Pipes.NamedPipeServerStream($p.stop, 'In', 1, 'Byte', 'Asynchronous', 0, 0, $security)
                    } catch { $stop = $null }
                }
            }
        }
    }
    try {
        $start = New-Object Diagnostics.ProcessStartInfo
        $start.UseShellExecute = $false
        $start.WorkingDirectory = $folder
        $start.FileName = $program
        $start.Arguments = $line
        $process = [Diagnostics.Process]::Start($start)
        if ($stop) {
            $exited = New-Object Threading.ManualResetEvent($false)
            $exited.SafeWaitHandle = New-Object Microsoft.Win32.SafeHandles.SafeWaitHandle($process.Handle, $false)
            $asked = $stop.BeginWaitForConnection($null, $null)
            if ([Threading.WaitHandle]::WaitAny([Threading.WaitHandle[]] @($exited, $asked.AsyncWaitHandle)) -eq 1) {
                $kill = New-Object Diagnostics.ProcessStartInfo([IO.Path]::Combine([Environment]::SystemDirectory, 'taskkill.exe'), ('/F /T /PID ' + $process.Id))
                $kill.UseShellExecute = $false
                $kill.RedirectStandardOutput = $true
                $kill.RedirectStandardError = $true
                $null = [Diagnostics.Process]::Start($kill).WaitForExit(1000)
            }
        }
        $process.WaitForExit()
        $code = $process.ExitCode
    } finally {
        if ($letter) {
            [Environment]::CurrentDirectory = [Environment]::SystemDirectory
            $ours = $false
            if ($held) {
                for ($wait = 0; $wait -lt 20 -and [Tauminus.Drive]::Opens($letter) -gt 1; $wait++) { Start-Sleep -Milliseconds 100 }
                try { $ours = [Tauminus.Drive]::Alive($held) } catch { }
                $held.Dispose()
            }
            if ($ours) {
                try { $network.RemoveNetworkDrive($letter, $false, $false) } catch { }
            }
        }
    }
    exit $code
} catch {
    [Console]::Error.WriteLine('Tauminus could not start the agent: ' + $_.Exception.Message)
    exit 1
}"#;

/// Reads the fields of a local launch from the environment, clears them
/// before anything starts, and runs [`SCRIPT`] from them.
const LOCAL_FIELDS: &str = r"$ErrorActionPreference = 'Stop'
function Take([string] $name) {
    $key = 'TAUMINUS_LAUNCH_' + $name
    $value = [Environment]::GetEnvironmentVariable($key, 'Process')
    [Environment]::SetEnvironmentVariable($key, $null, 'Process')
    if ($null -ne $value) { $value.Substring(1) }
}
$count = [int](Take 'COUNT')
$p = [pscustomobject]@{
    mode = Take 'MODE'
    program = Take 'PROGRAM'
    line = Take 'LINE'
    batch = Take 'BATCH'
    refusal = Take 'REFUSAL'
    stop = Take 'STOP'
    head = Take 'HEAD'
    tail = Take 'TAIL'
    safe = Take 'SAFE'
    script = Take 'SCRIPT'
    args = @(for ($i = 0; $i -lt $count; $i++) { Take ('ARG_' + $i) })
}
& ([ScriptBlock]::Create($p.script))
";

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn too_long(what: &str, length: usize, limit: usize) -> CommandError {
    launch_error(format!(
        "The launch arguments make a {what} of {length} characters, over its limit of {limit}. Shorten the agent's launch arguments in Settings."
    ))
}

/// Quotes one word for `CommandLineToArgvW` and the Microsoft C runtime. O(n).
pub(super) fn windows_word(value: &str) -> String {
    let mut quoted = String::from("\"");
    let mut slashes = 0;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        if ch == '"' {
            slashes = slashes * 2 + 1;
        }
        quoted.extend(repeat_n('\\', slashes));
        quoted.push(ch);
        slashes = 0;
    }
    quoted.extend(repeat_n('\\', slashes * 2));
    quoted.push('"');
    quoted
}

/// Appends one word for a batch file run by cmd.exe, as the Rust standard
/// library quotes `Command` arguments for one (CVE-2024-24576): a word with
/// any ASCII symbol outside a known safe set is quoted, `"` doubles, and each
/// `%` becomes `%%cd:~,%`, which cmd.exe reads as `%` followed by an empty
/// substring of `%cd%`, so no `%name%` expands. O(n).
fn batch_word(line: &mut String, word: &str) {
    const UNQUOTED: &str = r"#$*+-./:?@\_";
    let quote = word.is_empty()
        || word.ends_with('\\')
        || word.chars().any(|c| {
            (c.is_ascii() && !(c.is_ascii_alphanumeric() || UNQUOTED.contains(c))) || c.is_control()
        });
    if quote {
        line.push('"');
    }
    let mut slashes = 0;
    for c in word.chars() {
        if c == '\\' {
            slashes += 1;
        } else {
            if c == '"' {
                line.extend(repeat_n('\\', slashes));
                line.push('"');
            } else if c == '%' {
                line.push_str("%%cd:~,");
            }
            slashes = 0;
        }
        line.push(c);
    }
    if quote {
        line.extend(repeat_n('\\', slashes));
        line.push('"');
    }
}

/// The arguments of cmd.exe that run `script` with `args`. cmd.exe drops the
/// outer quotes after `/c`; `/v:OFF` leaves `!` alone. O(n).
fn batch_line(script: &str, args: &[String]) -> Result<String, CommandError> {
    if script.contains('"') || script.ends_with('\\') {
        return Err(launch_error(
            "The batch launcher's path cannot be passed to cmd.exe.",
        ));
    }
    let mut line = format!("/e:ON /v:OFF /d /c \"\"{script}\"");
    for arg in args {
        // cmd.exe ends a command at a line break.
        if arg.contains(['\r', '\n']) {
            return Err(launch_error(
                "A batch launcher cannot receive an argument with a line break. Remove the line break from the agent's launch arguments.",
            ));
        }
        line.push(' ');
        batch_word(&mut line, arg);
    }
    line.push('"');
    Ok(line)
}

/// A folder cmd.exe cannot start in: it would run in the Windows folder
/// instead. The SSH terminal refuses the same folders for cmd.exe
/// (`windows_folder.ps1`).
fn network_folder(folder: &str) -> bool {
    folder.starts_with(['\\', '/'])
}

/// The quoted words of a native command line. O(n).
fn native_line(args: &[String]) -> String {
    args.iter()
        .map(|word| windows_word(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What runs the plan's program: `PowerShell` itself for a script, cmd.exe
/// with its whole command for a batch file, a batch file in a network
/// folder, or the program with its quoted words.
#[derive(Debug, PartialEq, Eq)]
enum Target<'a> {
    Script {
        program: &'a str,
        args: &'a [String],
    },
    /// A batch launcher in a network folder, which the host starts by the
    /// first rule of the module's list that applies: `line` holds the
    /// words `node.exe` gets after the script's path, `batch` the
    /// drive-letter cmd.exe command line, and `args` the words of a `.ps1`
    /// launcher. When cmd.exe cannot take the words, `batch` is empty and
    /// `refusal` holds the sentence the host prints if it chooses cmd.exe.
    Network {
        program: &'a str,
        args: &'a [String],
        line: String,
        batch: String,
        refusal: String,
    },
    Batch {
        line: String,
    },
    Process {
        program: &'a str,
        line: String,
    },
}

/// The target of `plan` started in `folder`, with the limit of the process
/// that receives the words checked. O(n) in the plan.
///
/// # Errors
/// A plan without an executable, a batch launcher with a word cmd.exe
/// cannot take, or a command line over its process's limit.
fn target<'a>(plan: &'a LaunchPlan, folder: Option<&str>) -> Result<Target<'a>, CommandError> {
    let (program, args) = plan
        .argv
        .split_first()
        .ok_or_else(|| launch_error("missing executable"))?;
    let extension = program
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match extension.as_deref() {
        Some("ps1") => Ok(Target::Script { program, args }),
        Some("cmd" | "bat") => {
            let network = folder.is_some_and(network_folder);
            // In a network folder cmd.exe gets the same line as from a
            // drive letter.
            let batch = batch_line(program, args).and_then(|batch| {
                let length = units(&batch);
                if length > CMD_LINE {
                    return Err(too_long("batch command", length, CMD_LINE));
                }
                Ok(batch)
            });
            if !network {
                return batch.map(|line| Target::Batch { line });
            }
            // `node.exe` sees its path, the script's and the words; both
            // paths fit in the room the plan keeps.
            let line = native_line(args);
            let length = units(&windows_word(program)) + 1 + units(&line);
            if length > PROCESS_LINE {
                return Err(too_long("Windows command line", length, PROCESS_LINE));
            }
            // Only the host knows whether cmd.exe runs the launcher.
            let (batch, refusal) = match batch {
                Ok(batch) => (batch, String::new()),
                Err(error) => (String::new(), error.message),
            };
            Ok(Target::Network {
                program,
                args,
                line,
                batch,
                refusal,
            })
        }
        _ => {
            let line = native_line(args);
            // The process sees the quoted program, a space and the words.
            let length = units(&windows_word(program)) + 1 + units(&line);
            if length > PROCESS_LINE {
                return Err(too_long("Windows command line", length, PROCESS_LINE));
            }
            Ok(Target::Process { program, line })
        }
    }
}

/// The `-EncodedCommand` of `script`, each line without its indentation.
/// No script here holds a string that spans lines. O(n).
fn encode(script: &str) -> String {
    let script = script
        .lines()
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n");
    STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )
}

fn powershell(flags: &str, script: &str) -> String {
    format!(
        "powershell.exe -NoLogo -NoProfile{flags} -EncodedCommand {}",
        encode(script)
    )
}

/// The `-EncodedCommand` of a local launch, which reads its fields and
/// its script from the variables of [`local_env`].
pub(super) fn local_command() -> String {
    encode(LOCAL_FIELDS)
}

/// [`SCRIPT`] with its limits, the drive API, the stop pipe's rights and
/// the refusal filled in.
fn script() -> String {
    SCRIPT
        .replace("SHIM_BYTES", &SHIM_BYTES.to_string())
        .replace("DRIVE_API", DRIVE_API)
        .replace("STOP_ACCESS", &STOP_ACCESS.to_string())
        .replace("NO_DRIVE", NO_DRIVE)
}

/// Removes legacy launch files older than
/// [`STAGED_LIFETIME_MINUTES`]: only the names older clients used, and never a
/// file of another account, which its access list keeps from this one.
fn sweep() -> String {
    format!(
        r"try {{
    $stale = [DateTime]::UtcNow.AddMinutes(-{STAGED_LIFETIME_MINUTES})
    Get-ChildItem -LiteralPath ([IO.Path]::GetTempPath()) -Filter 'tauminus-launch-*.json' -File -ErrorAction SilentlyContinue |
        Where-Object {{ $_.Name -cmatch '^tauminus-launch-[0-9a-f]{{32}}\.json$' -and $_.LastWriteTimeUtc -lt $stale }} |
        Remove-Item -Force -ErrorAction SilentlyContinue
}} catch {{ }}
"
    )
}

/// The environment variables that carry a local launch's fields. The
/// plan's own variables go to the process as they are. The folder is the
/// process's working directory.
///
/// # Errors
/// What [`target`] refuses, or a field over the limit of one variable.
pub(super) fn local_env(
    plan: &LaunchPlan,
    folder: Option<&str>,
) -> Result<Vec<(String, String)>, CommandError> {
    fn put_args(put: &mut dyn FnMut(&str, &str), args: &[String]) {
        put("COUNT", &args.len().to_string());
        for (index, arg) in args.iter().enumerate() {
            put(&format!("ARG_{index}"), arg);
        }
    }
    let mut fields = Vec::new();
    let mut put = |name: &str, value: &str| {
        fields.push((format!("{LAUNCH_PREFIX}{name}"), format!(".{value}")));
    };
    put("SCRIPT", &script());
    match target(plan, folder)? {
        Target::Script { program, args } => {
            put("MODE", "script");
            put("PROGRAM", program);
            put_args(&mut put, args);
        }
        Target::Network {
            program,
            args,
            line,
            batch,
            refusal,
        } => {
            put("MODE", "network");
            put("PROGRAM", program);
            put("LINE", &line);
            put("BATCH", &batch);
            put("REFUSAL", &refusal);
            put("HEAD", SHIM_HEAD);
            put("TAIL", SHIM_TAIL);
            put("SAFE", SHIM_PATH);
            put_args(&mut put, args);
        }
        Target::Batch { line } => {
            put("MODE", "batch");
            put("LINE", &line);
        }
        Target::Process { program, line } => {
            put("MODE", "process");
            put("PROGRAM", program);
            put("LINE", &line);
        }
    }
    if let Some(length) = fields
        .iter()
        .map(|(_, value)| units(value))
        .find(|&length| length > ENV_VALUE)
    {
        return Err(too_long("launch environment value", length, ENV_VALUE));
    }
    Ok(fields)
}

/// The fields of a launch over SSH as JSON. O(n) in the plan.
fn remote_data(plan: &LaunchPlan, folder: Option<&str>) -> Result<Vec<u8>, CommandError> {
    let mut data = match target(plan, folder)? {
        Target::Script { program, args } => {
            serde_json::json!({ "mode": "script", "program": program, "args": args })
        }
        Target::Network {
            program,
            args,
            line,
            batch,
            refusal,
        } => serde_json::json!({
            "mode": "network",
            "program": program,
            "args": args,
            "line": line,
            "batch": batch,
            "refusal": refusal,
            "head": SHIM_HEAD,
            "tail": SHIM_TAIL,
            "safe": SHIM_PATH,
        }),
        Target::Batch { line } => serde_json::json!({ "mode": "batch", "line": line }),
        Target::Process { program, line } => {
            serde_json::json!({ "mode": "process", "program": program, "line": line })
        }
    };
    data["folder"] = folder.into();
    data["env"] = serde_json::json!(plan.env);
    data["script"] = script().into();
    Ok(data.to_string().into_bytes())
}

/// 32 hex digits no other call returns.
fn unique() -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let mut name = String::new();
    for _ in 0..2 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(COUNT.fetch_add(1, Ordering::Relaxed));
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos()),
        );
        write!(name, "{:016x}", hasher.finish()).expect("String");
    }
    name
}

/// An independent named pipe for one remote launch.
pub(super) fn launch_pipe() -> String {
    format!("tauminus-launch-{}", unique())
}

/// The pipe a local launch's script listens on for a stop, as a path, and
/// the variable that gives it its name. The script opens it only for (2)
/// with a letter it mapped, and only this account may connect.
pub(super) fn local_stop() -> (String, (String, String)) {
    let name = format!("tauminus-stop-{}", unique());
    (
        format!(r"\\.\pipe\{name}"),
        (format!("{LAUNCH_PREFIX}STOP"), format!(".{name}")),
    )
}

/// Ends a local launch through its script first, so the script can end
/// cmd.exe's process tree and remove the letter it mapped. Connecting to
/// the pipe is the request. When no script listens, or on a second request,
/// the terminal ends the launch at once; a script that does not exit is
/// killed when the session's close grace runs out.
pub(super) struct StopFirst {
    pipe: String,
    asked: AtomicBool,
    inner: Box<dyn Terminator>,
}

impl StopFirst {
    pub(super) fn new(pipe: String, inner: Box<dyn Terminator>) -> Self {
        Self {
            pipe,
            asked: AtomicBool::new(false),
            inner,
        }
    }
}

impl Terminator for StopFirst {
    fn terminate(&self) {
        if !self.asked.swap(true, Ordering::SeqCst) && ask(&self.pipe) {
            return;
        }
        self.inner.terminate();
    }

    fn kill(&self) {
        self.inner.kill();
    }
}

/// Connects to the stop pipe at `pipe` with only the rights its access
/// list grants, [`STOP_ACCESS`]; elsewhere, as in the tests on Linux, a
/// file opened for writing stands in for it. Whether it connected.
fn ask(pipe: &str) -> bool {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::access_mode(&mut options, STOP_ACCESS);
    #[cfg(not(windows))]
    options.write(true);
    options.open(pipe).is_ok()
}

/// The non-PTY staging command hands the complete payload to a bounded relay
/// in the SSH account. Its PTY reads from the relay over a second connection.
///
/// # Errors
/// What [`target`] refuses.
pub(super) fn remote_launch(
    plan: &LaunchPlan,
    folder: Option<&str>,
    name: &str,
) -> Result<(String, PlainStaging), CommandError> {
    let data = remote_data(plan, folder)?;
    // Win32_Process.Create starts the relay outside the staging SSH job. The
    // channel can close before the agent opens, including on one-slot hosts.
    let relay = format!(
        r"$ErrorActionPreference = 'Stop'
try {{
    $user = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $acl = New-Object IO.Pipes.PipeSecurity
    $acl.SetOwner($user)
    $acl.SetAccessRuleProtection($true, $false)
    $acl.AddAccessRule([IO.Pipes.PipeAccessRule]::new($user, 'FullControl', 'Allow'))
    $pipe = [IO.Pipes.NamedPipeServerStream]::new('{name}', 'InOut', 1, 'Byte', 'Asynchronous', 4096, 4096, $acl)
    try {{
        if (!$pipe.WaitForConnectionAsync().Wait({PIPE_TIMEOUT_MS})) {{ exit 1 }}
        $buf = New-Object IO.MemoryStream
        if (!$pipe.CopyToAsync($buf).Wait({PIPE_TIMEOUT_MS})) {{ exit 1 }}
        $pipe.Disconnect()
        if (!$pipe.WaitForConnectionAsync().Wait({PIPE_TIMEOUT_MS})) {{ exit 1 }}
        $bytes = $buf.ToArray()
        if (!$pipe.WriteAsync($bytes, 0, $bytes.Length).Wait({PIPE_TIMEOUT_MS})) {{ exit 1 }}
    }} finally {{ $pipe.Dispose() }}
}} catch {{ exit 1 }}"
    );
    // Verify the owner on the connected handle before sending data or
    // trusting the script. Identification prevents server impersonation.
    let client = |right: &str| {
        format!(
            r"$pipe = [IO.Pipes.NamedPipeClientStream]::new('.', '{name}', [IO.Pipes.PipeAccessRights]'{right}, ReadPermissions', 'Asynchronous', 'Identification', 'None')
    $pipe.Connect({PIPE_TIMEOUT_MS})
    $user = [Security.Principal.WindowsIdentity]::GetCurrent().User
    if (!$pipe.GetAccessControl().GetOwner([Security.Principal.SecurityIdentifier]).Equals($user)) {{ throw 'owner' }}"
        )
    };
    let writer = client("WriteData");
    let reader = client("ReadData");
    let sweep = sweep();
    let write = format!(
        r#"$ErrorActionPreference = 'Stop'
{sweep}try {{
    $buffer = New-Object IO.MemoryStream
    [Console]::OpenStandardInput().CopyTo($buffer)
    $bytes = $buffer.ToArray()
    if ($bytes.Length -eq 0 -or $bytes[$bytes.Length - 1] -ne 49) {{ throw 'incomplete' }}
    $worker = @'
{relay}
'@
    $cmd = '"' + (Join-Path $PSHOME 'powershell.exe') + '" -NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand ' + [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($worker))
    if (([wmiclass]'Win32_Process').Create($cmd).ReturnValue -ne 0) {{ throw 'relay' }}
    {writer}
    try {{
        if (!$pipe.WriteAsync($bytes, 0, $bytes.Length).Wait({PIPE_TIMEOUT_MS})) {{ throw 'timeout' }}
    }} finally {{ $pipe.Dispose() }}
}} catch {{
    [Console]::Error.WriteLine('Tauminus could not stage the agent launch data.')
    exit 1
}}
exit 0"#
    );
    let read = format!(
        r"$ErrorActionPreference = 'Stop'
try {{
    {reader}
    try {{
        $buffer = New-Object IO.MemoryStream
        if (!$pipe.CopyToAsync($buffer).Wait({PIPE_TIMEOUT_MS})) {{ throw 'timeout' }}
        $bytes = $buffer.ToArray()
        if ($bytes.Length -eq 0 -or $bytes[$bytes.Length - 1] -ne 49) {{ throw 'incomplete' }}
        $p = ConvertFrom-Json ([Text.Encoding]::UTF8.GetString($bytes, 0, $bytes.Length - 1))
        if ($p.script -isnot [string]) {{ throw 'missing script' }}
    }} finally {{ $pipe.Dispose() }}
}} catch {{
    [Console]::Error.WriteLine('Tauminus could not read the agent launch data.')
    exit 1
}}
& ([ScriptBlock]::Create($p.script))"
    );
    Ok((
        powershell("", &read),
        PlainStaging {
            write: powershell(" -NonInteractive", &write),
            data,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tauminus_domain::agent_launch::AgentCli;
    use tauminus_domain::agent_status::Source;

    const NAME: &str = "tauminus-launch-0123456789abcdef0123456789abcdef";

    /// The script path of an npm launcher whose text is `text`, relative to
    /// the launcher's folder, or `None` for any other text. The script in
    /// [`SCRIPT`] makes the same check on the host. O(n).
    fn shim_script(text: &str) -> Option<&str> {
        let target = text.strip_prefix(SHIM_HEAD)?.strip_suffix(SHIM_TAIL)?;
        let safe = !target.is_empty()
            && target.chars().all(|c| SHIM_PATH.contains(c))
            && !target.starts_with('\\')
            && !target.ends_with('\\');
        safe.then_some(target)
    }

    fn plan(program: &str, args: &[&str]) -> LaunchPlan {
        LaunchPlan {
            cli: AgentCli::Custom,
            argv: std::iter::once(program)
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect(),
            env: vec![("TAUMINUS_AGENT", "key".into())],
            status: Source::Screen,
        }
    }

    /// The script of an `-EncodedCommand`, or of a command that ends in one.
    fn script_of(command: &str) -> String {
        let bytes = STANDARD
            .decode(command.rsplit(' ').next().unwrap())
            .unwrap();
        let words = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect::<Vec<_>>();
        String::from_utf16(&words).unwrap()
    }

    /// The fields of a local launch as the script reads them back.
    fn fields(vars: &[(String, String)]) -> BTreeMap<String, String> {
        vars.iter()
            .map(|(name, value)| {
                (
                    name.strip_prefix(LAUNCH_PREFIX).unwrap().to_owned(),
                    value.strip_prefix('.').unwrap().to_owned(),
                )
            })
            .collect()
    }

    fn remote(
        launch: &LaunchPlan,
        folder: Option<&str>,
    ) -> (String, PlainStaging, serde_json::Value) {
        let (command, staging) = remote_launch(launch, folder, NAME).unwrap();
        let data = serde_json::from_slice(&staging.data).unwrap();
        (command, staging, data)
    }

    #[test]
    fn crt_words_keep_quotes_empty_words_and_trailing_slashes() {
        assert_eq!(windows_word(""), "\"\"");
        assert_eq!(
            windows_word("quoted \"text\" and a trailing slash\\"),
            "\"quoted \\\"text\\\" and a trailing slash\\\\\""
        );
    }

    #[test]
    fn batch_words_are_quoted_as_the_standard_library_does() {
        let word = |text: &str| {
            let mut line = String::new();
            batch_word(&mut line, text);
            line
        };
        assert_eq!(word("--model"), "--model");
        assert_eq!(word(""), "\"\"");
        assert_eq!(
            word("Use 100% of the input"),
            "\"Use 100%%cd:~,% of the input\""
        );
        assert_eq!(word("%PATH%"), "\"%%cd:~,%PATH%%cd:~,%\"");
        assert_eq!(word("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(word(r"C:\dir\"), r#""C:\dir\\""#);
        assert_eq!(word("a&b|c<d>e^f!g"), "\"a&b|c<d>e^f!g\"");
    }

    #[test]
    fn a_batch_launcher_takes_a_percent_sign_and_refuses_only_a_line_break() {
        let argument = "Use 100% of the input";
        let launch = plan(r"C:\npm\claude.cmd", &["--append-system-prompt", argument]);
        assert_eq!(
            target(&launch, None).unwrap(),
            Target::Batch {
                line: r#"/e:ON /v:OFF /d /c ""C:\npm\claude.cmd" --append-system-prompt "Use 100%%cd:~,% of the input"""#.into()
            }
        );
        let error = target(&plan(r"C:\npm\claude.cmd", &["two\nlines"]), None).unwrap_err();
        assert!(!error.message.contains("two"));
    }

    /// What cmd-shim 6.0.3 (npm 10) writes for a global install of a
    /// package whose bin is `bin/codex.js` with `#!/usr/bin/env node`:
    /// `<prefix>\codex.cmd`. cmd-shim 8.0.0 (npm 11) writes the same bytes.
    const GLOBAL_SHIM: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n)\r\n\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n";

    #[test]
    fn npm_launchers_parse_only_in_their_exact_form() {
        // A global install and a project's `node_modules\.bin`.
        assert_eq!(
            shim_script(GLOBAL_SHIM),
            Some(r"node_modules\@openai\codex\bin\codex.js")
        );
        let local = GLOBAL_SHIM.replace(
            r"node_modules\@openai\codex\bin\codex.js",
            r"..\@google\gemini-cli\dist\index.js",
        );
        assert_eq!(
            shim_script(&local),
            Some(r"..\@google\gemini-cli\dist\index.js")
        );
        let target = r#""%dp0%\node_modules\@openai\codex\bin\codex.js" %*"#;
        // What cmd-shim writes for other shebangs, which runs more than
        // node and the script.
        let shebang_args = GLOBAL_SHIM.replace(r#""%_prog%"  "#, r#""%_prog%" --no-warnings "#);
        let shebang_vars = GLOBAL_SHIM.replace(
            "CALL :find_dp0\r\n",
            "CALL :find_dp0\r\n@SET NODE_ENV=production\r\n",
        );
        let shell = GLOBAL_SHIM
            .replace(r"%dp0%\node.exe", r"%dp0%\/bin/sh.exe")
            .replace(r#""_prog=node""#, r#""_prog=/bin/sh""#);
        let native = format!(
            "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n{}\r\n",
            target.replace(r#"codex.js" %*"#, r#"codex.exe"   %*"#)
        );
        for (case, text) in [
            ("shebang arguments", shebang_args),
            ("shebang variables", shebang_vars),
            ("a shell script", shell),
            ("a native target", native),
            ("line feeds only", GLOBAL_SHIM.replace("\r\n", "\n")),
            ("a line after it", format!("{GLOBAL_SHIM}echo more\r\n")),
            ("a byte order mark", format!("\u{feff}{GLOBAL_SHIM}")),
            (
                "a hand-written launcher",
                "@echo off\r\nnode \"%~dp0cli.js\" %*\r\n".into(),
            ),
            (
                "no script",
                GLOBAL_SHIM.replace(r"node_modules\@openai\codex\bin\codex.js", ""),
            ),
            (
                "an expanded name",
                GLOBAL_SHIM.replace("codex.js", "%PATH%.js"),
            ),
            ("a delayed name", GLOBAL_SHIM.replace("codex.js", "!x!.js")),
            (
                "a quote",
                GLOBAL_SHIM.replace("codex.js", r#"codex.js" & calc & ""#),
            ),
            (
                "another drive",
                GLOBAL_SHIM.replace(r"node_modules\@openai", r"C:\x"),
            ),
            (
                "a trailing backslash",
                GLOBAL_SHIM.replace("codex.js", "codex\\"),
            ),
            (
                "a leading backslash",
                GLOBAL_SHIM.replace(r"node_modules\@openai", r"\x"),
            ),
            (
                "a non-ASCII name",
                GLOBAL_SHIM.replace("codex.js", "c\u{f3}dex.js"),
            ),
        ] {
            assert_eq!(shim_script(&text), None, "{case}");
        }
    }

    /// Words with every character cmd.exe treats specially, an empty word
    /// and a trailing backslash.
    const NETWORK_WORDS: [&str; 7] = [
        "",
        "say \"hi\"",
        "trailing\\",
        "100% %PATH% ^&|<>!",
        "!PATH! ^^ \"&\" (x)",
        "two words",
        "%%cd:~,%",
    ];

    #[test]
    fn a_batch_launcher_in_a_network_folder_carries_the_drive_letter_command_line() {
        let line = native_line(&NETWORK_WORDS.map(str::to_owned));
        assert_eq!(
            line,
            r#""" "say \"hi\"" "trailing\\" "100% %PATH% ^&|<>!" "!PATH! ^^ \"&\" (x)" "two words" "%%cd:~,%""#
        );
        for program in [r"C:\npm\codex.cmd", r"C:\Tools\Agent.BAT"] {
            let launch = plan(program, &NETWORK_WORDS);
            // What cmd.exe runs from a drive letter, byte for byte.
            let Target::Batch { line: drive } = target(&launch, Some(r"C:\Work")).unwrap() else {
                panic!("batch");
            };
            assert_eq!(drive, batch_line(program, &launch.argv[1..]).unwrap());
            assert_eq!(fields(&local_env(&launch, None).unwrap())["MODE"], "batch");
            for folder in [r"\\files\projects\app", "//files/projects/app"] {
                let local = fields(&local_env(&launch, Some(folder)).unwrap());
                assert_eq!(local["MODE"], "network");
                assert_eq!(local["PROGRAM"], program);
                assert_eq!(local["LINE"], line);
                assert_eq!(local["BATCH"], drive);
                assert_eq!(local["REFUSAL"], "");
                assert_eq!(local["COUNT"], NETWORK_WORDS.len().to_string());
                for (index, word) in NETWORK_WORDS.iter().enumerate() {
                    assert_eq!(local[&format!("ARG_{index}")], *word);
                }
                let (_, _, data) = remote(&launch, Some(folder));
                assert_eq!(data["mode"], "network");
                assert_eq!(data["program"], program);
                assert_eq!(data["line"], line.as_str());
                assert_eq!(data["batch"], drive.as_str());
                assert_eq!(data["refusal"], "");
                assert_eq!(data["args"], serde_json::json!(NETWORK_WORDS));
                assert_eq!(data["folder"], folder);
            }
        }
        // PowerShell and a native executable keep a network folder as they are.
        for (program, mode) in [
            (r"C:\Tools\codex.exe", "process"),
            (r"C:\Tools\codex.ps1", "script"),
        ] {
            let (_, _, data) = remote(&plan(program, &[]), Some(r"\\files\app"));
            assert_eq!(data["mode"], mode);
            assert_eq!(data["program"], program);
        }
        // In a network folder cmd.exe takes the line a drive letter gives,
        // up to the same limit.
        let fits = "x".repeat(CMD_LINE - 32);
        let launch = plan(r"C:\a.cmd", &[&fits]);
        let Target::Batch { line } = target(&launch, Some(r"C:\Work")).unwrap() else {
            panic!("batch");
        };
        assert_eq!(units(&line), CMD_LINE);
        let Target::Network { batch, refusal, .. } = target(&launch, Some(r"\\files\app")).unwrap()
        else {
            panic!("network");
        };
        assert_eq!((batch, refusal), (line, String::new()));
        let over = "x".repeat(CMD_LINE - 31);
        let launch = plan(r"C:\a.cmd", &[&over]);
        assert!(target(&launch, Some(r"C:\Work")).is_err());
        let Target::Network { batch, refusal, .. } = target(&launch, Some(r"\\files\app")).unwrap()
        else {
            panic!("network");
        };
        assert_eq!(batch, "");
        assert!(refusal.contains("characters") && !refusal.contains("xxx"));
    }

    /// A multi-line prompt and 1,100 `%` signs, 8 characters each on
    /// cmd.exe's line: a native executable takes both, cmd.exe neither.
    fn node_only_words() -> [String; 3] {
        [
            "--append-system-prompt".into(),
            "first line\nsecond line".into(),
            "%".repeat(1_100),
        ]
    }

    #[test]
    fn a_network_folder_checks_cmd_exe_s_limits_only_where_cmd_exe_runs() {
        let words = node_only_words();
        let words = words.each_ref().map(String::as_str);
        let launch = plan(r"C:\npm\codex.cmd", &words);
        // From a drive letter cmd.exe always runs it: refused up front.
        let lines = target(&plan(r"C:\npm\codex.cmd", &words[..2]), None).unwrap_err();
        assert!(lines.message.contains("line break"));
        assert!(local_env(&launch, Some(r"C:\Work")).is_err());
        assert!(remote_launch(&launch, Some(r"C:\Work"), NAME).is_err());
        let percents = plan(r"C:\npm\codex.cmd", &[words[2]]);
        let size = target(&percents, None).unwrap_err();
        assert!(size.message.contains("batch command of 8") && !size.message.contains('%'));
        let Target::Network { refusal, .. } = target(&percents, Some(r"\\files\app")).unwrap()
        else {
            panic!("network");
        };
        assert_eq!(refusal, size.message);
        // In a network folder the launch starts, the words travel to node
        // unchanged, and the refusal waits for the host to choose cmd.exe.
        for folder in [r"\\files\app", "//files/app"] {
            let local = fields(&local_env(&launch, Some(folder)).unwrap());
            let (_, _, data) = remote(&launch, Some(folder));
            assert_eq!(local["MODE"], "network");
            assert_eq!(data["mode"], "network");
            assert_eq!(local["LINE"], native_line(&launch.argv[1..]));
            assert_eq!(data["line"], local["LINE"].as_str());
            for (index, word) in words.iter().enumerate() {
                assert_eq!(local[&format!("ARG_{index}")], *word);
            }
            assert_eq!(data["args"], serde_json::json!(words));
            assert_eq!(local["BATCH"], "");
            assert_eq!(data["batch"], "");
            // The sentence a drive letter gives, without the words.
            assert_eq!(local["REFUSAL"], lines.message);
            assert_eq!(data["refusal"], lines.message.as_str());
            assert!(!local["REFUSAL"].contains("second"));
        }
        // The host prints it only in the branch of rule 2, before the
        // letter or cmd.exe; rule 1 never reads it.
        let script = script();
        assert_eq!(script.matches("$p.refusal").count(), 2);
        let node = script.find("if ($node) {").unwrap();
        let other = script
            .find("} else {\n            if ($p.refusal) {")
            .unwrap();
        let refuse = script
            .find("if ($p.refusal) {\n                [Console]::Error.WriteLine($p.refusal)\n                exit 1\n            }")
            .unwrap();
        let map = script.find("$network.MapNetworkDrive(").unwrap();
        let start = script.find("[Diagnostics.Process]::Start($start)").unwrap();
        assert!(node < other && other < refuse && refuse < map && map < start);
        assert!(LOCAL_FIELDS.contains("refusal = Take 'REFUSAL'"));
    }

    #[test]
    fn a_letter_the_script_maps_runs_the_drive_letter_line_as_a_drive_letter_does() {
        let script = script();
        // cmd.exe is the system's, never one in the project folder. It gets
        // the line a drive letter gives and starts in the folder through the
        // letter: no outer process, no variable read by cmd.exe, no `pushd`.
        assert!(
            script.contains("$cmd = [IO.Path]::Combine([Environment]::SystemDirectory, 'cmd.exe')")
        );
        let program = script
            .find("$program = $cmd\n            $line = $p.batch")
            .unwrap();
        let mapped = block(&script, MAPPED);
        assert!(program < script.find(mapped).unwrap());
        assert!(mapped.contains("$folder = $letter + $below"));
        for absent in [
            "pushd",
            "popd",
            "$line =",
            "$program =",
            "TAUMINUS_LAUNCH_",
            "SetEnvironmentVariable",
        ] {
            assert!(!mapped.contains(absent), "{absent}");
        }
        assert!(script.contains("$start.WorkingDirectory = $folder"));
        assert!(script.contains("$start.FileName = $program"));
        assert!(script.contains("$start.Arguments = $line"));
        // That line is the one a drive letter starts.
        let launch = plan(r"C:\npm\codex.cmd", &NETWORK_WORDS);
        let Target::Network { batch, .. } = target(&launch, Some(r"\\f\a")).unwrap() else {
            panic!("network");
        };
        let Target::Batch { line } = target(&launch, None).unwrap() else {
            panic!("batch");
        };
        assert_eq!(batch, line);
    }

    #[test]
    fn the_script_maps_the_first_free_letter_and_holds_the_folder_at_once() {
        let script = script();
        let mapped = block(&script, MAPPED);
        // The API compiles before any letter is mapped. When it does not,
        // the launch holds nothing and never removes its letter.
        let api = mapped
            .find(&format!(
                "try {{ Add-Type -Namespace Tauminus -Name Drive -MemberDefinition '{DRIVE_API}' }} catch {{ }}"
            ))
            .unwrap();
        // Free letters from `Z:` down to `D:`; a letter in use or
        // remembered refuses the mapping, and the next one is tried. The
        // mapping is not saved in the profile.
        let used = mapped
            .find("$used = [IO.Directory]::GetLogicalDrives()")
            .unwrap();
        let each = mapped
            .find("for ($c = 90; -not $letter -and $c -ge 68; $c--) {")
            .unwrap();
        let map = mapped
            .find("$network.MapNetworkDrive($name, $share, $false)\n                            $letter = $name\n                        } catch { }")
            .unwrap();
        // The folder cmd.exe starts in is held through the letter right
        // after the mapping, before the pipe and before cmd.exe starts.
        let hold = mapped
            .find("if ($letter) {\n                    $folder = $letter + $below\n                    try { $held = [Tauminus.Drive]::Hold($folder) } catch { }")
            .unwrap();
        let pipe = mapped.find("if ($p.stop) {").unwrap();
        assert!(api < used && used < each && each < map && map < hold && hold < pipe);
        let start = script.find("[Diagnostics.Process]::Start($start)").unwrap();
        assert!(script.find(mapped).unwrap() + mapped.len() < start);
        assert_eq!(script.matches("MapNetworkDrive").count(), 1);
        // Only the mapping sets the letter the script may remove.
        assert_eq!(script.matches("$letter = ").count(), 2);
        assert!(script.contains("$letter = ''\n    $held = $null"));
        // One line of C# 5 that a `PowerShell` string holds.
        assert!(!DRIVE_API.contains(['\'', '\n', '\r']));
    }

    const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const SYNCHRONIZE: u32 = 0x0010_0000;

    #[test]
    fn the_letter_is_held_through_the_project_folder_with_read_attributes_only() {
        let script = script();
        // The one open of the hold is the folder cmd.exe starts in, never
        // the share's root, which the user may not be allowed to list.
        assert_eq!(script.matches("[Tauminus.Drive]::Hold(").count(), 1);
        assert!(script.contains("[Tauminus.Drive]::Hold($folder)"));
        assert_eq!(script.matches("$folder = $letter + $below").count(), 1);
        assert!(script.contains("$start.WorkingDirectory = $folder"));
        assert!(!script.contains("Hold($letter"));
        // `Hold` makes one `CreateFileW` call on its argument.
        assert_eq!(DRIVE_API.matches("CreateFileW(").count(), 2);
        let call = "CreateFileW(folder, ";
        let at = DRIVE_API.find(call).unwrap() + call.len();
        let mask = &DRIVE_API[at..at + DRIVE_API[at..].find(',').unwrap()];
        let mask = u32::from_str_radix(mask.strip_prefix("0x").unwrap(), 16).unwrap();
        assert_eq!(mask, FILE_READ_ATTRIBUTES | SYNCHRONIZE);
        assert_eq!(mask & FILE_LIST_DIRECTORY, 0);
        // Every share mode, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS,
        // and null when the open fails.
        assert!(DRIVE_API.contains(
            "public static Microsoft.Win32.SafeHandles.SafeFileHandle Hold(string folder) { Microsoft.Win32.SafeHandles.SafeFileHandle file = CreateFileW(folder, 0x100080, 7, IntPtr.Zero, 3, 0x02000000, IntPtr.Zero); if (file.IsInvalid) { file.Dispose(); return null; } return file; }"
        ));
        // The query reads FILE_BASIC_INFO (class 0, 40 bytes), which needs
        // FILE_READ_ATTRIBUTES and no other right.
        assert!(DRIVE_API.contains(
            "public static bool Alive(Microsoft.Win32.SafeHandles.SafeFileHandle file) { return GetFileInformationByHandleEx(file, 0, new byte[40], 40); }"
        ));
        assert!(!DRIVE_API.contains("GetFileInformationByHandle("));
        // The count of opens reads ui1_refcount, after three pointers and
        // two DWORDs of USE_INFO_1, and frees the buffer.
        assert!(DRIVE_API.contains(
            "public static int Opens(string letter) { IntPtr information; if (NetUseGetInfo(null, letter, 1, out information) != 0) { return -1; } try { return Marshal.ReadInt32(information, 3 * IntPtr.Size + 8); } finally { NetApiBufferFree(information); } }"
        ));
    }

    #[test]
    fn the_host_checks_npm_launchers_as_the_parser_does() {
        // The template travels with the fields, exactly, on both transports.
        let launch = plan(r"C:\npm\codex.cmd", &["--model", "o4"]);
        let local = fields(&local_env(&launch, Some(r"\\files\app")).unwrap());
        let (_, _, remote) = remote(&launch, Some(r"\\files\app"));
        for (name, key, value) in [
            ("HEAD", "head", SHIM_HEAD),
            ("TAIL", "tail", SHIM_TAIL),
            ("SAFE", "safe", SHIM_PATH),
        ] {
            assert_eq!(local[name], value);
            assert_eq!(remote[key], value);
        }
        assert_eq!(
            format!(
                "{SHIM_HEAD}{}{SHIM_TAIL}",
                r"node_modules\@openai\codex\bin\codex.js"
            ),
            GLOBAL_SHIM
        );
        assert!(SHIM_BYTES > GLOBAL_SHIM.len());
        let script = script();
        assert!(script.contains(&format!("$file.Length -le {SHIM_BYTES}")));
        // The same tests as `shim_script`, ordinal, before anything starts.
        for check in [
            "$rest = $text.Length - $p.head.Length - $p.tail.Length",
            "$rest -gt 0 -and $text.StartsWith($p.head, 'Ordinal') -and $text.EndsWith($p.tail, 'Ordinal')",
            "$target = $text.Substring($p.head.Length, $rest)",
            r"if ($target -and -not $target.Trim($p.safe.ToCharArray()) -and -not $target.StartsWith('\') -and -not $target.EndsWith('\'))",
        ] {
            assert!(script.contains(check), "{check}");
        }
        // node.exe beside the launcher, else the first on PATH that is a
        // native executable; never a .js file, never the current folder.
        assert!(script.contains(r"$node = $dp0 + '\node.exe'"));
        assert!(script.contains("$_ -ne '.js'"));
        assert!(
            script.contains(
                "if ([IO.Path]::GetExtension($node) -notin '.exe', '.com') { $node = '' }"
            )
        );
        // Node sees the script as the launcher passes it, then the words.
        // Without a template or a node.exe the batch launcher itself runs.
        let node = script.find("if ($node) {").unwrap();
        let other = script
            .find("} else {\n            if ($p.refusal)")
            .unwrap();
        assert!(node < other);
        assert!(script[node..other].contains(r#"$line = '"' + $dp0 + '\' + $target + '"'"#));
        assert!(script[node..other].contains("if ($p.line) { $line += ' ' + $p.line }"));
        assert!(script.contains("$start.FileName = $program"));
        assert!(script.contains("$start.Arguments = $line"));
    }

    /// The text of [`SCRIPT`] from `from` to the end of the first block
    /// that opens there, by brace count; a `}` before it is skipped. O(n).
    fn block<'a>(script: &'a str, from: &str) -> &'a str {
        let start = script.find(from).unwrap();
        let mut depth = 0_usize;
        for (index, c) in script[start..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' if depth > 0 => {
                    depth -= 1;
                    if depth == 0 {
                        return &script[start..=start + index];
                    }
                }
                _ => {}
            }
        }
        panic!("no end for {from}");
    }

    /// Where the script maps a letter of its own.
    const MAPPED: &str = "} else {\n                try { Add-Type";
    /// Where the script removes the letter it mapped.
    const CLEANUP: &str = "} finally {\n        if ($letter) {";

    #[test]
    fn a_letter_that_maps_the_share_already_is_used_and_never_removed() {
        let script = script();
        // The share is the folder's first two parts, and the folder below
        // it is joined to the letter that maps it.
        assert!(script.contains(r"$share = [regex]::Match($folder, '^\\\\[^\\]+\\[^\\]+').Value"));
        assert!(script.contains(r"$below = $folder.Substring($share.Length).TrimEnd('\') + '\'"));
        // A letter is used only when it maps exactly that share and the
        // folder is there through it; the first such letter wins.
        assert!(script.contains(
            r"if (-not $reuse -and $drives[$i] -match '^[A-Z]:$' -and $drives[$i + 1] -eq $share -and [IO.Directory]::Exists($drives[$i] + $below)) { $reuse = $drives[$i] + $below }"
        ));
        // Listing the drives may fail; then a letter is mapped as before.
        assert!(script.contains(
            "try {\n                $network = New-Object -ComObject WScript.Network\n                $drives = @($network.EnumNetworkDrives())\n            } catch { }"
        ));
        // The used letter runs cmd.exe as a drive letter does. `$letter`
        // stays empty, so the removal under `if ($letter)` never runs, and
        // no pipe asks the script to end anything.
        let used = script
            .find("if ($reuse) {\n                $folder = $reuse\n            } else {\n                try { Add-Type")
            .unwrap();
        let refuse = script.find("if ($p.refusal) {").unwrap();
        let program = script
            .find("$program = $cmd\n            $line = $p.batch")
            .unwrap();
        assert!(refuse < program && program < used);
        let mapped = block(&script, MAPPED);
        for inside in [
            "MapNetworkDrive",
            "[Tauminus.Drive]::Hold",
            "NamedPipeServerStream",
        ] {
            assert!(mapped.contains(inside), "{inside}");
        }
        assert_eq!(script.matches("NamedPipeServerStream").count(), 1);
        let removal = block(&script, CLEANUP);
        assert!(removal.contains("RemoveNetworkDrive"));
        assert_eq!(script.matches("RemoveNetworkDrive").count(), 1);
    }

    #[test]
    fn the_script_removes_a_letter_only_while_its_handle_on_it_answers() {
        let script = script();
        // Nothing else unmaps, and nothing forces.
        for absent in [
            "net use",
            "pushd",
            "popd",
            "Get-ChildItem",
            "tauminus-drive-",
            "CreateNoWindow",
        ] {
            assert!(!script.contains(absent), "{absent}");
        }
        // The removal runs once cmd.exe has exited, and also when it could
        // not start, with the script's own folder off the share.
        let wait = script
            .find("$process.WaitForExit()\n        $code = $process.ExitCode\n    } finally {\n        if ($letter) {")
            .unwrap();
        let cleanup = block(&script, CLEANUP);
        assert!(wait < script.find(cleanup).unwrap());
        let off = cleanup
            .find("[Environment]::CurrentDirectory = [Environment]::SystemDirectory")
            .unwrap();
        // While the handle is still open, the script waits up to two
        // seconds for the other files open through the letter to close.
        let idle = cleanup
            .find("$ours = $false\n            if ($held) {\n                for ($wait = 0; $wait -lt 20 -and [Tauminus.Drive]::Opens($letter) -gt 1; $wait++) { Start-Sleep -Milliseconds 100 }")
            .unwrap();
        // The held folder must then answer a query: after a forced removal
        // it does not, whatever maps the letter now. Without a handle the
        // letter stays.
        let query = cleanup
            .find("try { $ours = [Tauminus.Drive]::Alive($held) } catch { }\n                $held.Dispose()\n            }")
            .unwrap();
        // Then the handle is closed and the letter goes at once, with
        // force and profile off, which fails while a file is open on it.
        let remove = cleanup
            .find("if ($ours) {\n                try { $network.RemoveNetworkDrive($letter, $false, $false) } catch { }\n            }")
            .unwrap();
        assert!(off < idle && idle < query && query < remove);
    }

    #[test]
    fn a_refused_removal_is_final_and_nothing_resolves_the_letter_after_it() {
        let script = script();
        let cleanup = block(&script, CLEANUP);
        // After the handle is closed the letter is used once, by the
        // removal, whose failure ends the cleanup: no second open by
        // letter, no second removal, no wait, no loop.
        let closed = cleanup.find("$held.Dispose()").unwrap();
        let after = &cleanup[closed..];
        assert_eq!(after.matches("$letter").count(), 1);
        assert_eq!(
            after
                .matches("$network.RemoveNetworkDrive($letter, $false, $false)")
                .count(),
            1
        );
        assert!(after.contains("try { $network.RemoveNetworkDrive($letter, $false, $false) } catch { }\n            }\n        }"));
        for absent in [
            "Hold",
            "Alive",
            "Opens",
            "Start-Sleep",
            "for (",
            "while",
            "Map",
        ] {
            assert!(!after.contains(absent), "{absent}");
        }
        // In the whole script: one hold, one query, one removal, and the
        // retry of the earlier design is gone.
        assert_eq!(script.matches("[Tauminus.Drive]::Hold(").count(), 1);
        assert_eq!(script.matches("[Tauminus.Drive]::Alive(").count(), 1);
        assert_eq!(script.matches("RemoveNetworkDrive").count(), 1);
        assert_eq!(script.matches("$held.Dispose()").count(), 1);
        assert!(!script.contains("$try"));
        // Before the close, the letter is read only to count its opens.
        let before = &cleanup[..closed];
        assert_eq!(before.matches("$letter").count(), 2);
        assert!(before.starts_with("} finally {\n        if ($letter) {"));
        assert!(before.contains("[Tauminus.Drive]::Opens($letter)"));
    }

    #[test]
    fn a_stop_ends_cmd_exe_s_tree_then_the_script_removes_the_letter() {
        let script = script();
        // The pipe exists only for a letter the script maps, and only this
        // account may connect to it. It is made before cmd.exe starts, so
        // a stop that comes once the process is there finds it.
        let mapped = block(&script, MAPPED);
        let pipe = block(mapped, "if ($p.stop) {");
        assert!(pipe.contains(&format!(
            "$security.AddAccessRule((New-Object IO.Pipes.PipeAccessRule([Security.Principal.WindowsIdentity]::GetCurrent().User, [IO.Pipes.PipeAccessRights] {STOP_ACCESS}, 'Allow')))"
        )));
        assert!(pipe.contains(
            "$stop = New-Object IO.Pipes.NamedPipeServerStream($p.stop, 'In', 1, 'Byte', 'Asynchronous', 0, 0, $security)"
        ));
        assert!(pipe.contains("} catch { $stop = $null }"));
        // The script waits for cmd.exe or a stop. A stop ends cmd.exe's
        // whole tree by process, never with a console Ctrl+C, which would
        // ask "Terminate batch job (Y/N)?".
        let start = script.find("[Diagnostics.Process]::Start($start)").unwrap();
        let waits = script.find("if ($stop) {").unwrap();
        let wait = script.find("$process.WaitForExit()").unwrap();
        assert!(start < waits && waits < wait);
        let stop = block(&script, "if ($stop) {");
        assert!(stop.contains(
            "if ([Threading.WaitHandle]::WaitAny([Threading.WaitHandle[]] @($exited, $asked.AsyncWaitHandle)) -eq 1) {"
        ));
        assert!(stop.contains(
            "New-Object Diagnostics.ProcessStartInfo([IO.Path]::Combine([Environment]::SystemDirectory, 'taskkill.exe'), ('/F /T /PID ' + $process.Id))"
        ));
        assert!(stop.contains("$null = [Diagnostics.Process]::Start($kill).WaitForExit(1000)"));
        for absent in [
            "GenerateConsoleCtrlEvent",
            "CTRL_C",
            "/C /PID",
            "Stop-Process",
        ] {
            assert!(!script.contains(absent), "{absent}");
        }
        // The pipe's name comes in its own field, cleared before anything
        // starts, so the agent never sees it.
        assert!(LOCAL_FIELDS.contains("stop = Take 'STOP'"));
        let (path, (variable, value)) = local_stop();
        assert_eq!(variable, format!("{LAUNCH_PREFIX}STOP"));
        let name = value.strip_prefix('.').unwrap();
        assert_eq!(path, format!(r"\\.\pipe\{name}"));
        let hex = name.strip_prefix("tauminus-stop-").unwrap();
        assert_eq!(hex.len(), 32);
        assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(local_stop().0, path);
    }

    #[test]
    fn the_stop_client_asks_for_exactly_the_rights_the_pipe_grants() {
        // FILE_WRITE_DATA, FILE_READ_ATTRIBUTES and SYNCHRONIZE.
        assert_eq!(STOP_ACCESS, 0x0010_0082);
        // Never FILE_APPEND_DATA, which on a pipe is
        // FILE_CREATE_PIPE_INSTANCE, and no generic right such as
        // GENERIC_WRITE, which holds it.
        assert_eq!(STOP_ACCESS & 0x0000_0004, 0);
        assert_eq!(STOP_ACCESS & 0xF000_0000, 0);
        // The script grants that mask and nothing else, as a number.
        let script = script();
        assert!(script.contains("[IO.Pipes.PipeAccessRights] 1048706, 'Allow'"));
        assert_eq!(script.matches("PipeAccessRule(").count(), 1);
        assert!(!script.contains("'ReadWrite'"));
    }

    /// A terminator that records what it was asked.
    struct Recorded(std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>);

    impl Terminator for Recorded {
        fn terminate(&self) {
            self.0.lock().unwrap().push("terminate");
        }

        fn kill(&self) {
            self.0.lock().unwrap().push("kill");
        }
    }

    fn stop_first(
        pipe: &std::path::Path,
    ) -> (
        StopFirst,
        std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) {
        let calls = std::sync::Arc::default();
        let stop = StopFirst::new(
            pipe.to_str().unwrap().to_owned(),
            Box::new(Recorded(std::sync::Arc::clone(&calls))),
        );
        (stop, calls)
    }

    #[test]
    fn a_stop_asks_the_script_once_and_then_ends_the_launch_itself() {
        // A file this test may write stands in for a pipe a script listens
        // on: opening it for writing is the request.
        let listening = std::env::temp_dir().join(format!("tauminus-stop-test-{}", unique()));
        std::fs::write(&listening, b"").unwrap();
        let (stop, calls) = stop_first(&listening);
        stop.terminate();
        assert!(calls.lock().unwrap().is_empty());
        // A second request, as from a view that closed too, ends it at once,
        // and the close grace's kill reaches the process.
        stop.terminate();
        stop.kill();
        assert_eq!(*calls.lock().unwrap(), ["terminate", "kill"]);
        let _ = std::fs::remove_file(&listening);
        // No script listens, as for every other launch: the terminal ends
        // the launch at once.
        let (stop, calls) = stop_first(&listening);
        stop.terminate();
        assert_eq!(*calls.lock().unwrap(), ["terminate"]);
    }

    #[test]
    fn a_launcher_no_letter_can_map_falls_back_to_powershell_only_under_its_policy() {
        let script = script();
        let mapped = block(&script, MAPPED);
        // Only when no letter was mapped, before anything starts.
        let unmapped = mapped
            .find("} else {\n                    $companion")
            .unwrap();
        let companion = mapped
            .find("$companion = [IO.Path]::ChangeExtension($p.program, '.ps1')")
            .unwrap();
        let policy = mapped
            .find("[IO.File]::Exists($companion) -and [string](Get-ExecutionPolicy) -notin 'Restricted', 'Undefined'")
            .unwrap();
        let run = mapped.find("& $companion @words").unwrap();
        let refuse = mapped
            .find(&format!(
                "[Console]::Error.WriteLine('{NO_DRIVE}')\n                    exit 1"
            ))
            .unwrap();
        let pipe = mapped.find("if ($p.stop) {").unwrap();
        assert!(
            unmapped < companion
                && companion < policy
                && policy < run
                && run < refuse
                && refuse < pipe
        );
        let start = script.find("[Diagnostics.Process]::Start($start)").unwrap();
        assert!(script.find(mapped).unwrap() + mapped.len() < start);
        // The policy is read, never set.
        assert!(!script.contains("Set-ExecutionPolicy") && !script.contains(" -ExecutionPolicy"));
        assert!(!NO_DRIVE.contains('\''));
    }

    #[test]
    fn every_staging_sweeps_launch_files_left_past_their_lifetime() {
        let (command, staging, _) = remote(&plan(r"C:\a.exe", &[]), None);
        // As the commands carry it, without indentation.
        let sweep = sweep()
            .lines()
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(sweep.contains(&format!("AddMinutes(-{STAGED_LIFETIME_MINUTES})")));
        assert!(sweep.contains("[IO.Path]::GetTempPath()"));
        assert!(sweep.contains(r"-cmatch '^tauminus-launch-[0-9a-f]{32}\.json$'"));
        assert!(script_of(&staging.write).contains(&sweep));
        assert!(!script_of(&command).contains(&sweep));
    }

    #[test]
    fn local_fields_round_trip_every_word_once() {
        let words = ["", "two words", "say \"hi\"", "trailing\\", "100% $(x) '@"];
        let script = fields(&local_env(&plan(r"C:\Tools\tool.ps1", &words), None).unwrap());
        assert_eq!(script["MODE"], "script");
        assert_eq!(script["PROGRAM"], r"C:\Tools\tool.ps1");
        assert_eq!(script["COUNT"], words.len().to_string());
        for (index, word) in words.iter().enumerate() {
            assert_eq!(script[&format!("ARG_{index}")], *word);
        }
        let native = fields(&local_env(&plan(r"C:\Tools\tool.exe", &words), None).unwrap());
        assert_eq!(native["MODE"], "process");
        assert_eq!(
            native["LINE"],
            words
                .iter()
                .map(|w| windows_word(w))
                .collect::<Vec<_>>()
                .join(" ")
        );
        // An empty field still has a variable.
        assert!(
            local_env(&plan(r"C:\Tools\tool.ps1", &[""]), None)
                .unwrap()
                .iter()
                .all(|(_, value)| !value.is_empty())
        );
        // The plan's variables go to the process as they are, not here.
        assert!(native.keys().all(|name| name != "TAUMINUS_AGENT"));
    }

    #[test]
    fn remote_data_round_trips_and_no_command_carries_it() {
        let marker = "only-once-marker";
        let words = [
            marker,
            "it's $(not) run'@\u{2028}'@",
            "two\nlines",
            "\"quoted\"",
        ];
        let (command, staging, data) =
            remote(&plan(r"C:\Tools\tool.ps1", &words), Some(r"C:\Work"));
        assert_eq!(data["mode"], "script");
        assert_eq!(data["args"], serde_json::json!(words));
        assert_eq!(data["env"][0], serde_json::json!(["TAUMINUS_AGENT", "key"]));
        let (_, _, native) = remote(&plan(r"C:\Tools\tool.exe", &words), None);
        assert_eq!(
            native["line"],
            words
                .iter()
                .map(|w| windows_word(w))
                .collect::<Vec<_>>()
                .join(" ")
        );
        assert_eq!(
            String::from_utf8_lossy(&staging.data)
                .matches(marker)
                .count(),
            1
        );
        for command in [&command, &staging.write] {
            let script = script_of(command);
            assert!(!script.contains(marker));
            assert!(script.contains(NAME));
        }
        assert!(!script_of(&local_command()).contains(marker));
    }

    #[test]
    fn the_remote_commands_have_one_size_whatever_the_plan() {
        let small = remote_launch(&plan(r"C:\a.exe", &[]), None, NAME).unwrap();
        let quotes = "\"".repeat(MAX_ARG_BYTES);
        let large = remote_launch(&plan(r"C:\a.exe", &[&quotes]), Some(r"C:\Work"), NAME).unwrap();
        assert_eq!(small.0.len(), large.0.len());
        assert_eq!(small.1.write, large.1.write);
        // Every command fits cmd.exe, the shell Windows `OpenSSH` runs it
        // with; the local one too, though it starts without cmd.exe.
        for command in [&large.0, &large.1.write] {
            assert!(command.len() <= CMD_LINE, "{}", command.len());
        }
        assert!(local_command().len() <= CMD_LINE);
        // The script travels with the fields on both transports.
        let script = script();
        assert!(units(&script) <= ENV_VALUE);
        let data = serde_json::from_slice::<serde_json::Value>(&large.1.data).unwrap();
        assert_eq!(data["script"], script.as_str());
        let local = fields(&local_env(&plan(r"C:\a.exe", &[]), None).unwrap());
        assert_eq!(local["SCRIPT"], script);
        assert!(script_of(&local_command()).ends_with("& ([ScriptBlock]::Create($p.script))"));
        let write = script_of(&large.1.write);
        assert!(write.contains("SetAccessRuleProtection($true, $false)"));
        assert!(write.contains("$acl.SetOwner($user)"));
        let read = script_of(&large.0);
        assert!(read.contains("GetOwner([Security.Principal.SecurityIdentifier]).Equals($user)"));
        assert!(read.ends_with("& ([ScriptBlock]::Create($p.script))"));
    }

    #[test]
    fn pipe_names_are_unique_and_need_no_quoting() {
        let first = launch_pipe();
        let second = launch_pipe();
        assert_ne!(first, second);
        for name in [first, second] {
            let middle = name.strip_prefix("tauminus-launch-").unwrap();
            assert_eq!(middle.len(), 32);
            assert!(middle.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn the_largest_accepted_arguments_fit_both_transports() {
        // The cases of the review: 8,180 quote marks on This computer, 4,000
        // bytes of ASCII on a saved host.
        let review_quotes = "\"".repeat(8_180);
        let review_ascii = "x".repeat(4_000);
        // What Settings accepts at most, in one word and in many.
        let longest = "\"".repeat(MAX_ARG_BYTES);
        let piece = "\"".repeat(MAX_ARG_BYTES / MAX_ARGS);
        let cases: [Vec<&str>; 4] = [
            vec![&review_quotes],
            vec![&review_ascii],
            vec![&longest],
            vec![&piece; MAX_ARGS],
        ];
        for args in cases {
            assert!(
                tauminus_domain::agent_launch::validate_arg_list(
                    &args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>()
                )
                .is_ok()
            );
            let launch = plan(r"C:\Program Files\agent\agent.exe", &args);
            let vars = local_env(&launch, Some(r"C:\Work")).unwrap();
            assert!(vars.iter().all(|(_, value)| units(value) <= ENV_VALUE));
            let line = &fields(&vars)["LINE"];
            assert!(units(line) <= PROCESS_LINE);
            let (_, _, data) = remote(&launch, Some(r"C:\Work"));
            assert_eq!(data["line"], line.as_str());
        }
    }

    #[test]
    fn launches_over_a_limit_are_refused_by_size_without_their_contents() {
        let quotes = "\"".repeat(MAX_ARG_BYTES);
        let percents = "%".repeat(2000);
        for launch in [
            // Every quote mark needs a backslash before it on the command line.
            plan(r"C:\a.exe", &[&quotes, &quotes, &quotes]),
            plan(r"C:\a.cmd", &[&percents]),
        ] {
            for error in [
                local_env(&launch, None).unwrap_err(),
                remote_launch(&launch, None, NAME).unwrap_err(),
            ] {
                let message = error.message;
                assert!(message.contains("characters"), "{message}");
                assert!(!message.contains("%%") && !message.contains("\"\""));
            }
        }
    }

    /// The execution policy of every launch here: one that runs no script
    /// file, as on a Windows client that was never changed.
    #[cfg(windows)]
    const NO_SCRIPTS: (&str, &str) = ("PSExecutionPolicyPreference", "Restricted");

    #[cfg(windows)]
    fn spawn_local(launch: &LaunchPlan, folder: &std::path::Path) -> std::process::Child {
        spawn_stoppable(launch, folder, None)
    }

    /// Starts a local launch as the app does; with `stop`, with the pipe
    /// variable the app gives it.
    #[cfg(windows)]
    fn spawn_stoppable(
        launch: &LaunchPlan,
        folder: &std::path::Path,
        stop: Option<&(String, String)>,
    ) -> std::process::Child {
        std::process::Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-EncodedCommand", &local_command()])
            .envs(local_env(launch, folder.to_str()).unwrap())
            .envs(stop.cloned())
            .env(NO_SCRIPTS.0, NO_SCRIPTS.1)
            .current_dir(folder)
            .spawn()
            .unwrap()
    }

    #[cfg(windows)]
    fn run_local(launch: &LaunchPlan, folder: &std::path::Path) -> std::process::ExitStatus {
        spawn_local(launch, folder).wait().unwrap()
    }

    #[cfg(windows)]
    fn remote_shell(command: &str) -> std::process::Command {
        use std::os::windows::process::CommandExt as _;
        let mut shell = std::process::Command::new("cmd.exe");
        shell
            .raw_arg("/c")
            .raw_arg(command)
            .env(NO_SCRIPTS.0, NO_SCRIPTS.1);
        shell
    }

    #[cfg(windows)]
    fn stage_remote(command: &str, data: &[u8], complete: bool) -> std::process::ExitStatus {
        use std::io::Write as _;
        let mut child = remote_shell(command)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(data).unwrap();
        if complete {
            stdin.write_all(b"1").unwrap();
        }
        drop(stdin);
        child.wait().unwrap()
    }

    /// Runs each request through cmd.exe, in the same order as Windows OpenSSH.
    #[cfg(windows)]
    fn run_remote(launch: &LaunchPlan, folder: &std::path::Path) -> std::process::ExitStatus {
        let (command, staging) = remote_launch(launch, folder.to_str(), &launch_pipe()).unwrap();
        assert!(stage_remote(&staging.write, &staging.data, true).success());
        remote_shell(&command).status().unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn an_unread_launch_expires_without_another_request() {
        let name = launch_pipe();
        let launch = plan(r"C:\Windows\System32\whoami.exe", &[]);
        let (_, staging) = remote_launch(&launch, None, &name).unwrap();
        // Enumerating the pipe namespace observes the relay without connecting.
        let present = || {
            std::fs::read_dir(r"\\.\pipe\")
                .unwrap()
                .flatten()
                .any(|entry| entry.file_name() == std::ffi::OsStr::new(&name))
        };
        let write = script_of(&staging.write).replace(&PIPE_TIMEOUT_MS.to_string(), "3000");
        let write = powershell(" -NonInteractive", &write);
        assert!(!stage_remote(&write, &staging.data, false).success());
        assert!(!present());
        assert!(stage_remote(&write, &staging.data, true).success());
        assert!(present());
        // The staging request exited. No reader, cleanup or subsequent SSH request.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while present() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!present());
        assert!(run_remote(&launch, &std::env::temp_dir()).success());
    }

    #[cfg(windows)]
    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tauminus-plain-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("work")).unwrap();
        dir
    }

    #[cfg(windows)]
    #[test]
    fn a_batch_launcher_receives_percent_signs_literally() {
        let _launches = one_launcher();
        let dir = scratch("percent");
        let script = dir.join("echo.cmd");
        std::fs::write(&script, "@echo off\r\n>\"%~dp0out.txt\" echo(%*\r\n").unwrap();
        let argument = "Use 100% of %PATH% now";
        let script = script.to_str().unwrap();
        assert!(run_local(&plan(script, &["--append-system-prompt", argument]), &dir).success());
        let echoed = std::fs::read_to_string(dir.join("out.txt")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            echoed.trim_end(),
            format!("--append-system-prompt \"{argument}\"")
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_batch_launcher_runs_in_the_project_folder() {
        let _launches = one_launcher();
        let dir = scratch("folder");
        let work = dir.join("work");
        let script = dir.join("cd.cmd");
        std::fs::write(&script, "@echo off\r\n>>\"%~dp0cd.txt\" echo(%CD%\r\n").unwrap();
        let launch = plan(script.to_str().unwrap(), &[]);
        assert!(run_local(&launch, &work).success());
        assert!(run_remote(&launch, &work).success());
        let seen = std::fs::read_to_string(dir.join("cd.txt")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let seen = seen.lines().collect::<Vec<_>>();
        assert_eq!(seen.len(), 2);
        for line in seen {
            assert!(line.eq_ignore_ascii_case(work.to_str().unwrap()), "{line}");
        }
    }

    /// Starts Windows `PowerShell`, a native executable, with `last` as its
    /// last word; it exits 0 only when that word arrived unchanged.
    #[cfg(windows)]
    fn receives(run: impl Fn(&LaunchPlan) -> std::process::ExitStatus, mark: char, count: usize) {
        let root = std::env::var("SystemRoot").unwrap();
        let powershell = format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe");
        // `-Command` joins the words; the last one is a comment there.
        let last = format!("#{}", mark.to_string().repeat(count - 1));
        let check = format!(
            "if ([Environment]::GetCommandLineArgs()[-1] -ceq ('#' + [string][char]{} * {})) {{ exit 0 }}; exit 1",
            u32::from(mark),
            count - 1
        );
        let status = run(&plan(
            &powershell,
            &["-NoProfile", "-Command", &check, &last],
        ));
        assert!(status.success(), "{mark:?} x {count}");
    }

    #[cfg(windows)]
    #[test]
    fn a_native_executable_receives_the_reviewed_arguments_unchanged() {
        let _launches = one_launcher();
        let dir = scratch("native");
        let work = dir.join("work");
        receives(|launch| run_local(launch, &work), '"', 8_180);
        receives(|launch| run_remote(launch, &work), 'x', 4_000);
        receives(|launch| run_local(launch, &work), 'x', MAX_ARG_BYTES - 64);
        receives(|launch| run_remote(launch, &work), '"', MAX_ARG_BYTES - 64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `path` through the administrative share of its drive, a UNC path
    /// cmd.exe cannot start in. Needs an administrator, as CI runners are.
    #[cfg(windows)]
    fn unc(path: &std::path::Path) -> std::path::PathBuf {
        let text = path.to_str().unwrap();
        let (drive, rest) = text.split_once(':').unwrap();
        std::path::PathBuf::from(format!(r"\\localhost\{drive}${rest}"))
    }

    /// The `node.exe` on this runner's `PATH`.
    #[cfg(windows)]
    fn node_on_path() -> std::path::PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("node.exe"))
            .find(|node| node.is_file())
            .expect("node.exe on PATH")
    }

    #[cfg(windows)]
    #[test]
    fn an_npm_launcher_in_a_network_folder_runs_node_there_with_exact_words() {
        let _launches = one_launcher();
        let dir = scratch("shim");
        let share = unc(&dir.join("work"));
        assert!(share.is_dir(), "{}", share.display());
        // A batch-only install: the launcher and its script, no .ps1.
        let npm = dir.join("npm");
        let bin = npm.join(r"node_modules\@openai\codex\bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(npm.join("codex.cmd"), GLOBAL_SHIM).unwrap();
        std::fs::write(
            bin.join("codex.js"),
            "require('fs').appendFileSync(require('path').join(__dirname, 'seen.txt'), \
             JSON.stringify({ argv: process.argv.slice(2), cwd: process.cwd(), node: process.execPath }) + '\\n');\n\
             process.exitCode = 7;\n",
        )
        .unwrap();
        // With a multi-line prompt and `%` signs past cmd.exe's limit, which
        // node takes unchanged.
        let node_only = node_only_words();
        let args = [
            "",
            "say \"hi\"",
            "trailing\\",
            "100% %PATH% ^&|<>!",
            "two words",
            node_only[1].as_str(),
            node_only[2].as_str(),
        ];
        let launch = plan(npm.join("codex.cmd").to_str().unwrap(), &args);
        // The node.exe on PATH, then one beside the launcher, which wins.
        let path_node = node_on_path();
        let beside = npm.join("node.exe");
        for node in [&path_node, &beside] {
            if node == &beside {
                std::fs::copy(&path_node, &beside).unwrap();
            }
            assert_eq!(run_local(&launch, &share).code(), Some(7));
            assert_eq!(run_remote(&launch, &share).code(), Some(7));
        }
        // The policy holds: a script file is not run.
        std::fs::write(
            npm.join("codex.ps1"),
            "Set-Content -LiteralPath \"$PSScriptRoot\\ps.txt\" -Value ran\r\n",
        )
        .unwrap();
        let script = plan(npm.join("codex.ps1").to_str().unwrap(), &[]);
        assert!(!run_local(&script, &share).success());
        let seen = std::fs::read_to_string(bin.join("seen.txt")).unwrap_or_default();
        let refused = npm.join("ps.txt").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!refused);
        let seen = seen
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(seen.len(), 4);
        for (index, run) in seen.iter().enumerate() {
            assert_eq!(run["argv"], serde_json::json!(args), "{index}");
            let cwd = run["cwd"].as_str().unwrap();
            assert!(cwd.eq_ignore_ascii_case(share.to_str().unwrap()), "{cwd}");
            let node = std::path::Path::new(run["node"].as_str().unwrap());
            let expected = if index < 2 { &path_node } else { &beside };
            assert!(
                node.to_str()
                    .unwrap()
                    .eq_ignore_ascii_case(expected.to_str().unwrap()),
                "{}",
                node.display()
            );
        }
    }

    /// Runs the tests that launch one at a time: each compares the mappings
    /// it leaves with those before it, which another launch would change
    /// while it runs.
    #[cfg(windows)]
    fn one_launcher() -> std::sync::MutexGuard<'static, ()> {
        static LAUNCHES: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LAUNCHES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The network drives of this logon session as (letter, share).
    #[cfg(windows)]
    fn mapped() -> Vec<(String, String)> {
        let output = std::process::Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-Command",
                "$d = @((New-Object -ComObject WScript.Network).EnumNetworkDrives()); \
                 for ($i = 0; $i + 1 -lt $d.Count; $i += 2) { $d[$i] + ' ' + $d[$i + 1] }",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let mut drives = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(letter, share)| (letter.to_ascii_uppercase(), share.to_ascii_lowercase()))
            .collect::<Vec<_>>();
        drives.sort();
        drives
    }

    /// The share a launch maps for `path`, as `mapped` prints it.
    #[cfg(windows)]
    fn share_of(path: &std::path::Path) -> String {
        let text = path.to_str().unwrap().to_ascii_lowercase();
        let rest = text.strip_prefix(r"\\").unwrap();
        let mut parts = rest.splitn(3, '\\');
        format!(r"\\{}\{}", parts.next().unwrap(), parts.next().unwrap())
    }

    #[cfg(windows)]
    #[test]
    fn a_batch_launcher_in_a_network_folder_runs_there_as_from_a_drive_letter() {
        let _launches = one_launcher();
        let before = mapped();
        let dir = scratch("network");
        let work = dir.join("work");
        let share = unc(&work);
        assert!(share.is_dir(), "{}", share.display());
        // The npm launcher with a comment and a line added by hand: not the
        // template any more, so cmd.exe runs it.
        let npm = dir.join("npm");
        let bin = npm.join(r"node_modules\@openai\codex\bin");
        std::fs::create_dir_all(&bin).unwrap();
        let launcher = GLOBAL_SHIM.replacen(
            "@ECHO off\r\n",
            "@ECHO off\r\nrem Edited by hand.\r\n>>\"%~dp0cd.txt\" echo(%CD%\r\n",
            1,
        );
        assert_eq!(shim_script(&launcher), None);
        std::fs::write(npm.join("codex.cmd"), launcher).unwrap();
        std::fs::write(
            bin.join("codex.js"),
            "const fs = require('fs'), path = require('path');\n\
             fs.appendFileSync(path.join(__dirname, 'seen.txt'), \
             JSON.stringify({ argv: process.argv.slice(2), cwd: process.cwd() }) + '\\n');\n\
             fs.writeFileSync(path.join(process.cwd(), 'mark-' + process.pid), '');\n\
             process.exitCode = 7;\n",
        )
        .unwrap();
        let launch = plan(npm.join("codex.cmd").to_str().unwrap(), &NETWORK_WORDS);
        // From a drive letter, then from the share on both transports.
        assert_eq!(run_local(&launch, &work).code(), Some(7));
        assert_eq!(run_local(&launch, &share).code(), Some(7));
        assert_eq!(run_remote(&launch, &share).code(), Some(7));
        let after = mapped();
        let seen = std::fs::read_to_string(bin.join("seen.txt")).unwrap_or_default();
        let cds = std::fs::read_to_string(npm.join("cd.txt")).unwrap_or_default();
        let marks = std::fs::read_dir(&work)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .is_ok_and(|entry| entry.file_name().to_string_lossy().starts_with("mark-"))
            })
            .count();
        let _ = std::fs::remove_dir_all(&dir);
        // No letter is left behind.
        assert_eq!(after, before);
        let seen = seen
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let cds = cds.lines().collect::<Vec<_>>();
        assert_eq!((seen.len(), cds.len(), marks), (3, 3, 3));
        // The words arrive as they do from a drive letter.
        for run in &seen[1..] {
            assert_eq!(run["argv"], seen[0]["argv"]);
        }
        // %CD% is the drive letter's folder, then a mapped letter whose
        // folder is the share's: each run left its mark in `work`.
        let work = work.to_str().unwrap();
        assert!(cds[0].eq_ignore_ascii_case(work), "{}", cds[0]);
        for (cd, run) in cds[1..].iter().zip(&seen[1..]) {
            assert_eq!(cd.as_bytes()[1], b':', "{cd}");
            assert!(!cd[..1].eq_ignore_ascii_case(&work[..1]), "{cd}");
            assert!(cd[2..].eq_ignore_ascii_case(&work[2..]), "{cd}");
            assert!(run["cwd"].as_str().unwrap().eq_ignore_ascii_case(cd));
        }
    }

    /// Runs `command` in Windows `PowerShell` and returns its output lines.
    #[cfg(windows)]
    fn ps(command: &str) -> Vec<String> {
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-Command", command])
            .output()
            .unwrap();
        assert!(output.status.success(), "{command}");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The processes `parent` started, as (id, image name).
    #[cfg(windows)]
    fn children(parent: u32) -> Vec<(u32, String)> {
        ps(&format!(
            "Get-CimInstance Win32_Process -Filter 'ParentProcessId={parent}' | ForEach-Object {{ [string]$_.ProcessId + ' ' + $_.Name }}"
        ))
        .iter()
        .filter_map(|line| line.split_once(' '))
        .map(|(id, name)| (id.parse().unwrap(), name.to_ascii_lowercase()))
        .collect()
    }

    /// The one child of `parent` named `name`, once it has started.
    #[cfg(windows)]
    fn child_named(parent: u32, name: &str) -> u32 {
        let mut found = Vec::new();
        eventually(&format!("no single {name} under {parent}"), || {
            found = children(parent)
                .into_iter()
                .filter(|(_, image)| image == name)
                .map(|(id, _)| id)
                .collect();
            found.len() == 1
        });
        found[0]
    }

    #[cfg(windows)]
    fn kill(pid: u32, tree: bool) {
        let pid = pid.to_string();
        let mut args = vec!["/F", "/PID", pid.as_str()];
        if tree {
            args.push("/T");
        }
        assert!(
            std::process::Command::new("taskkill.exe")
                .args(&args)
                .status()
                .unwrap()
                .success()
        );
    }

    /// Polls `done` for up to 60 seconds.
    #[cfg(windows)]
    fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }

    /// A network launch of a batch launcher that waits, once it runs in a
    /// letter that maps the share, until it is killed or a `go` file
    /// appears next to it (then it exits with 0), for two minutes at most:
    /// the scratch folder, the launch, the (letter, share) it runs in, and
    /// the pipe that stops it.
    #[cfg(windows)]
    struct Waiting {
        dir: std::path::PathBuf,
        child: std::process::Child,
        drive: (String, String),
        share: String,
        pipe: String,
    }

    #[cfg(windows)]
    fn start_waiting(tag: &str) -> Waiting {
        let dir = scratch(tag);
        let share = unc(&dir.join("work"));
        let waits = dir.join("waits.cmd");
        std::fs::write(
            &waits,
            "@echo off\r\nrem Waits to be killed or told to end.\r\n>\"%~dp0cd.tmp\" echo(%CD%\r\nmove /y \"%~dp0cd.tmp\" \"%~dp0cd.txt\" >nul\r\nfor /l %%i in (1,1,120) do (\r\n  if exist \"%~dp0go\" exit /b 0\r\n  ping -n 2 127.0.0.1 >nul\r\n)\r\nexit /b 1\r\n",
        )
        .unwrap();
        let (pipe, variable) = local_stop();
        let child = spawn_stoppable(&plan(waits.to_str().unwrap(), &[]), &share, Some(&variable));
        let mut cd = String::new();
        eventually("the launcher never ran", || {
            cd = std::fs::read_to_string(dir.join("cd.txt")).unwrap_or_default();
            !cd.is_empty()
        });
        let drive = (cd[..2].to_ascii_uppercase(), share_of(&share));
        assert!(mapped().contains(&drive), "{drive:?}");
        Waiting {
            dir,
            child,
            drive,
            share: share.to_str().unwrap().to_owned(),
            pipe,
        }
    }

    /// Lets a waiting launch's batch launcher end with 0 and waits for the
    /// launch.
    #[cfg(windows)]
    fn finish(run: &mut Waiting) -> std::process::ExitStatus {
        std::fs::write(run.dir.join("go"), b"").unwrap();
        run.child.wait().unwrap()
    }

    #[cfg(windows)]
    fn map(letter: &str, share: &str, remembered: bool) {
        ps(&format!(
            "(New-Object -ComObject WScript.Network).MapNetworkDrive('{letter}', '{share}', ${remembered})"
        ));
    }

    /// Removes a letter by force, and its remembered connection with
    /// `remembered`.
    #[cfg(windows)]
    fn unmap(letter: &str, remembered: bool) {
        ps(&format!(
            "(New-Object -ComObject WScript.Network).RemoveNetworkDrive('{letter}', $true, ${remembered})"
        ));
    }

    /// The letters no drive uses, from `Z:` down, as a launch takes them.
    #[cfg(windows)]
    fn free_letters() -> Vec<String> {
        let used = mapped();
        ('D'..='Z')
            .rev()
            .map(|c| format!("{c}:"))
            .filter(|letter| {
                !std::path::Path::new(&format!(r"{letter}\")).exists()
                    && !used.iter().any(|(drive, _)| drive == letter)
            })
            .collect()
    }

    /// Runs a batch launcher in `work` and returns the letter it ran from.
    #[cfg(windows)]
    fn letter_of_run(dir: &std::path::Path, work: &std::path::Path, remote: bool) -> String {
        let cd = dir.join("ran.txt");
        let _ = std::fs::remove_file(&cd);
        let ran = dir.join("ran.cmd");
        std::fs::write(
            &ran,
            "@echo off\r\n>\"%~dp0ran.txt\" echo(%CD%\r\nexit /b 0\r\n",
        )
        .unwrap();
        let launch = plan(ran.to_str().unwrap(), &[]);
        let status = if remote {
            run_remote(&launch, work)
        } else {
            run_local(&launch, work)
        };
        assert!(status.success());
        std::fs::read_to_string(&cd).unwrap()[..2].to_ascii_uppercase()
    }

    #[cfg(windows)]
    #[test]
    fn a_killed_batch_launcher_s_letter_is_removed_by_the_script() {
        let _launches = one_launcher();
        let before = mapped();
        let mut run = start_waiting("child");
        // The script, then the drive-letter cmd.exe that runs the batch
        // launcher.
        let batch = child_named(run.child.id(), "cmd.exe");
        kill(batch, true);
        let status = run.child.wait().unwrap();
        let after = mapped();
        let _ = std::fs::remove_dir_all(&run.dir);
        assert!(!status.success());
        assert_eq!(after, before);
    }

    /// Stops a waiting launch as a stop the script does not answer does,
    /// the script and then the console's processes, before the script can
    /// remove the letter. With `replace`, the person first disconnects the
    /// letter and maps it again to the same share. Returns whether the
    /// letter was mapped after the stop and after three later launches.
    /// The later batch launches run from that letter.
    #[cfg(windows)]
    fn stopped(tag: &str, replace: bool) -> ([bool; 2], [bool; 3]) {
        let _launches = one_launcher();
        let before = mapped();
        let mut run = start_waiting(tag);
        let (letter, share) = run.drive.clone();
        if replace {
            ps(&format!(
                "$n = New-Object -ComObject WScript.Network; $n.RemoveNetworkDrive('{letter}', $true, $false); $n.MapNetworkDrive('{letter}', '{share}')"
            ));
        }
        let script = run.child.id();
        let batch = child_named(script, "cmd.exe");
        kill(script, false);
        let _ = run.child.wait();
        kill(batch, true);
        eventually("the batch launcher never exited", || {
            children(script).is_empty()
        });
        let after_stop = mapped().contains(&run.drive);
        let ok = run.dir.join("ok.cmd");
        std::fs::write(&ok, "@echo off\r\nexit /b 0\r\n").unwrap();
        let whoami = plan(r"C:\Windows\System32\whoami.exe", &[]);
        let work = std::path::PathBuf::from(&run.share);
        let results = [
            run_local(&whoami, &run.dir).success(),
            run_local(&plan(ok.to_str().unwrap(), &[]), &work).success(),
            run_remote(&plan(ok.to_str().unwrap(), &[]), &work).success(),
        ];
        assert_eq!(letter_of_run(&run.dir, &work, false), letter);
        assert_eq!(letter_of_run(&run.dir, &work, true), letter);
        let after_later = mapped().contains(&run.drive);
        unmap(&letter, false);
        let _ = std::fs::remove_dir_all(&run.dir);
        assert_eq!(mapped(), before);
        ([after_stop, after_later], results)
    }

    #[cfg(windows)]
    #[test]
    fn a_stopped_launch_leaves_its_letter_mapped_and_nothing_removes_it_later() {
        let (kept, results) = stopped("stopped", false);
        assert_eq!(results, [true; 3]);
        assert_eq!(kept, [true; 2]);
    }

    #[cfg(windows)]
    #[test]
    fn a_letter_the_person_mapped_again_survives_a_stopped_launch() {
        let (kept, results) = stopped("replaced", true);
        assert_eq!(results, [true; 3]);
        assert_eq!(kept, [true; 2]);
    }

    /// The administrative share of `path`'s drive by this computer's name,
    /// a share no other launch here maps.
    #[cfg(windows)]
    fn by_name(path: &std::path::Path) -> std::path::PathBuf {
        let host = std::env::var("COMPUTERNAME").unwrap();
        let text = unc(path).to_str().unwrap().to_owned();
        std::path::PathBuf::from(text.replacen(r"\\localhost\", &format!(r"\\{host}\"), 1))
    }

    /// Stops and launches again with one free letter: a stop the script does
    /// not answer leaves the letter, the next launch runs from it, and a
    /// stop the script answers through its pipe removes the letter it
    /// mapped, so a batch launch in a folder of another share, which no
    /// letter maps, maps it next and removes it when it ends. Every other
    /// free letter maps a third share of the same folder, which a launch
    /// never uses.
    #[cfg(windows)]
    #[test]
    fn a_stop_and_a_relaunch_work_with_one_free_letter() {
        let _launches = one_launcher();
        let before = mapped();
        let free = free_letters();
        let (last, others) = free.split_last().unwrap();
        let dir = scratch("one-letter");
        let work = unc(&dir.join("work"));
        let elsewhere = work
            .to_str()
            .unwrap()
            .replacen(r"\\localhost\", r"\\127.0.0.1\", 1);
        let elsewhere_share = share_of(std::path::Path::new(&elsewhere));
        for letter in others {
            map(letter, &elsewhere_share, false);
        }
        assert_eq!(free_letters(), [last.clone()]);
        // A stop the script does not answer, as over SSH.
        let mut first = start_waiting("one-letter-first");
        assert_eq!(&first.drive.0, last);
        let script = first.child.id();
        let batch = child_named(script, "cmd.exe");
        kill(script, false);
        let _ = first.child.wait();
        kill(batch, true);
        eventually("the batch launcher never exited", || {
            children(script).is_empty()
        });
        assert!(mapped().contains(&first.drive));
        assert!(free_letters().is_empty());
        // The launch after it runs from the letter the stop left, and leaves
        // it as it found it.
        let mut second = start_waiting("one-letter-second");
        assert_eq!(second.drive, first.drive);
        assert!(finish(&mut second).success());
        assert!(mapped().contains(&first.drive));
        // Without it, a launch maps the one free letter again, and a stop
        // through its pipe, opened with only the rights the pipe grants,
        // ends cmd.exe's tree and removes the letter.
        unmap(last, false);
        let mut third = start_waiting("one-letter-third");
        assert_eq!(&third.drive.0, last);
        let script = third.child.id();
        let batch = child_named(script, "cmd.exe");
        let (stop, calls) = stop_first(std::path::Path::new(&third.pipe));
        stop.terminate();
        assert!(
            calls.lock().unwrap().is_empty(),
            "the script did not take the stop"
        );
        eventually("the stopped launch never exited", || {
            third.child.try_wait().unwrap().is_some()
        });
        let alive = ps(&format!(
            "@(Get-CimInstance Win32_Process -Filter 'ProcessId={batch}').Count"
        ));
        assert_eq!(alive, ["0"]);
        assert_eq!(free_letters(), [last.clone()]);
        // So a batch launch on another share, which no letter maps, maps
        // the letter and runs, then removes it as it ends normally.
        let named = by_name(&dir.join("work"));
        assert!(named.is_dir(), "{}", named.display());
        assert!(!mapped().iter().any(|(_, share)| *share == share_of(&named)));
        assert_eq!(letter_of_run(&dir, &named, false), *last);
        assert_eq!(free_letters(), [last.clone()]);
        for letter in others {
            unmap(letter, false);
        }
        for run in [&first, &second, &third] {
            let _ = std::fs::remove_dir_all(&run.dir);
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mapped(), before);
    }

    /// What the person maps on a running launch's letter after removing it
    /// by force.
    #[cfg(windows)]
    #[derive(Clone, Copy)]
    enum Replacement {
        /// Saved in the profile, idle.
        Remembered,
        /// Not saved, with a file open on it.
        InUse,
        /// Not saved, with nothing open on it.
        Idle,
    }

    /// Ends a waiting launch normally after the person disconnected its
    /// letter by force and mapped it again to the same share as
    /// `replacement` says. Returns whether the replacement is still there
    /// and the folder is still reachable through it.
    #[cfg(windows)]
    fn replaced_during_a_run(tag: &str, replacement: Replacement) -> bool {
        let _launches = one_launcher();
        let before = mapped();
        let mut run = start_waiting(tag);
        let (letter, share) = run.drive.clone();
        let remembered = matches!(replacement, Replacement::Remembered);
        unmap(&letter, false);
        map(&letter, &share, remembered);
        let below = &run.share[share.len()..];
        let open = matches!(replacement, Replacement::InUse).then(|| {
            let file = format!(r"{letter}{below}\held.txt");
            std::fs::write(&file, b"held").unwrap();
            std::fs::File::open(&file).unwrap()
        });
        let status = finish(&mut run);
        let kept = mapped().contains(&run.drive)
            && std::path::Path::new(&format!(r"{letter}{below}")).is_dir();
        drop(open);
        unmap(&letter, remembered);
        let _ = std::fs::remove_dir_all(&run.dir);
        assert!(status.success());
        assert_eq!(mapped(), before);
        kept
    }

    #[cfg(windows)]
    #[test]
    fn a_remembered_mapping_made_during_a_run_survives_its_normal_end() {
        assert!(replaced_during_a_run("remembered", Replacement::Remembered));
    }

    #[cfg(windows)]
    #[test]
    fn a_mapping_in_use_made_during_a_run_survives_its_normal_end() {
        assert!(replaced_during_a_run("in-use", Replacement::InUse));
    }

    #[cfg(windows)]
    #[test]
    fn an_idle_unsaved_mapping_made_during_a_run_survives_its_normal_end() {
        assert!(replaced_during_a_run("idle", Replacement::Idle));
    }

    /// A launch that ends normally removes the letter it mapped, and only
    /// that one.
    #[cfg(windows)]
    #[test]
    fn a_launch_removes_its_own_letter_when_it_ends_normally() {
        let _launches = one_launcher();
        let before = mapped();
        let mut run = start_waiting("own");
        assert!(free_letters().iter().all(|letter| *letter != run.drive.0));
        assert!(finish(&mut run).success());
        let after = mapped();
        let _ = std::fs::remove_dir_all(&run.dir);
        assert!(!after.contains(&run.drive));
        assert_eq!(after, before);
    }

    /// A share whose root the user may traverse but not list, with full
    /// access to the project folder below it: a launch maps a letter, runs,
    /// and removes the letter when it ends, and the next launch, over SSH,
    /// maps and removes it again.
    #[cfg(windows)]
    #[test]
    fn a_share_whose_root_the_user_may_not_list_frees_its_letter_each_launch() {
        let _launches = one_launcher();
        let before = mapped();
        let free = free_letters();
        let dir = scratch("unlisted");
        let root = dir.join("root");
        std::fs::create_dir_all(root.join("work")).unwrap();
        let name = format!("tauminus-unlisted-{}", std::process::id());
        let user = ps("[Security.Principal.WindowsIdentity]::GetCurrent().Name").remove(0);
        ps(&format!(
            "$null = New-SmbShare -Name '{name}' -Path '{}' -FullAccess '{user}'",
            root.display()
        ));
        // Deny listing on the root only: the ACE does not inherit, so the
        // project folder keeps the access it inherits from the temp folder.
        let icacls = |args: &[&str]| {
            assert!(
                std::process::Command::new("icacls.exe")
                    .arg(&root)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        icacls(&["/deny", format!("{user}:(RD)").as_str()]);
        let work = std::path::PathBuf::from(format!(r"\\localhost\{name}\work"));
        let listed = ps(&format!(
            r"try {{ $null = [IO.Directory]::GetFileSystemEntries('\\localhost\{name}\'); 'listed' }} catch {{ 'refused' }}"
        ));
        let reached = work.is_dir();
        let first = letter_of_run(&dir, &work, false);
        let between = mapped();
        let second = letter_of_run(&dir, &work, true);
        let after = mapped();
        icacls(&["/remove:d", user.as_str()]);
        ps(&format!("Remove-SmbShare -Name '{name}' -Force"));
        let _ = std::fs::remove_dir_all(&dir);
        // The premise: the root refuses a listing, the project does not.
        assert_eq!(listed, ["refused"]);
        assert!(reached);
        assert_eq!(first, free[0]);
        assert_eq!(between, before);
        assert_eq!(second, first);
        assert_eq!(after, before);
    }

    /// Ends a waiting launch normally with a file open through its letter,
    /// then closes the file and maps the letter to another share, idle,
    /// which a retry by letter would remove. With `during`, that happens
    /// as soon as cmd.exe has exited, while the script is still cleaning
    /// up; else once the script has exited, after its one removal was
    /// refused. Returns whether the letter still mapped the launch's share
    /// when the script exited (`None` with `during`) and whether the new
    /// mapping survived.
    #[cfg(windows)]
    fn replaced_after_a_busy_end(tag: &str, during: bool) -> (Option<bool>, bool) {
        let _launches = one_launcher();
        let before = mapped();
        let mut run = start_waiting(tag);
        let (letter, share) = run.drive.clone();
        let below = &run.share[share.len()..];
        let file = format!(r"{letter}{below}\held.txt");
        std::fs::write(&file, b"held").unwrap();
        let held = std::fs::File::open(&file).unwrap();
        let other = share_of(&by_name(&run.dir.join("work")));
        assert_ne!(other, share);
        let script = run.child.id();
        child_named(script, "cmd.exe");
        std::fs::write(run.dir.join("go"), b"").unwrap();
        // The script may have removed its letter already once the file
        // closed, so the forced removal may find nothing to remove.
        let replace = || {
            ps(&format!(
                "$n = New-Object -ComObject WScript.Network; try {{ $n.RemoveNetworkDrive('{letter}', $true, $false) }} catch {{ }}; $n.MapNetworkDrive('{letter}', '{other}', $false)"
            ));
        };
        let (refused, status) = if during {
            eventually("the batch launcher never exited", || {
                children(script).is_empty()
            });
            drop(held);
            replace();
            (None, run.child.wait().unwrap())
        } else {
            let status = run.child.wait().unwrap();
            let refused = mapped().contains(&run.drive);
            drop(held);
            replace();
            (Some(refused), status)
        };
        std::thread::sleep(std::time::Duration::from_secs(3));
        let kept = mapped().contains(&(letter.clone(), other.clone()));
        unmap(&letter, false);
        let _ = std::fs::remove_dir_all(&run.dir);
        assert!(status.success());
        assert_eq!(mapped(), before);
        (refused, kept)
    }

    #[cfg(windows)]
    #[test]
    fn a_mapping_made_after_a_refused_removal_survives() {
        assert_eq!(
            replaced_after_a_busy_end("refused", false),
            (Some(true), true)
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_mapping_made_while_a_busy_letter_is_cleaned_up_survives() {
        assert_eq!(replaced_after_a_busy_end("busy", true), (None, true));
    }

    /// A letter the person mapped to the share is used by local and SSH
    /// launches, and stays mapped after them.
    #[cfg(windows)]
    #[test]
    fn a_letter_a_launch_used_is_never_removed() {
        let _launches = one_launcher();
        let before = mapped();
        let dir = scratch("reused");
        let work = unc(&dir.join("work"));
        let share = share_of(&work);
        let letter = free_letters()[0].clone();
        map(&letter, &share, false);
        assert_eq!(letter_of_run(&dir, &work, false), letter);
        assert_eq!(letter_of_run(&dir, &work, true), letter);
        let kept = mapped().contains(&(letter.clone(), share));
        unmap(&letter, false);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(kept);
        assert_eq!(mapped(), before);
    }

    #[cfg(windows)]
    #[test]
    fn a_staging_removes_launch_files_a_dropped_connection_left() {
        let _launches = one_launcher();
        let temp = std::env::temp_dir();
        // A connection dropped after its staging: the file stayed, and the
        // cleanup that would have run over that connection never did.
        let left = temp.join(format!("{}.json", launch_pipe()));
        let fresh = temp.join(format!("{}.json", launch_pipe()));
        let other = temp.join(format!("{}.json.keep", launch_pipe()));
        for path in [&left, &fresh, &other] {
            std::fs::write(path, b"{}").unwrap();
        }
        let old = std::time::SystemTime::now()
            - std::time::Duration::from_secs(u64::from(STAGED_LIFETIME_MINUTES) * 60 + 60);
        for path in [&left, &other] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        // The next launch on the same account sweeps before it stages.
        let dir = scratch("sweep");
        let status = run_remote(
            &plan(r"C:\Windows\System32\whoami.exe", &[]),
            &dir.join("work"),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(status.success());
        assert!(!left.exists());
        assert!(fresh.exists() && other.exists());
        let _ = std::fs::remove_file(&fresh);
        let _ = std::fs::remove_file(&other);
    }
}
