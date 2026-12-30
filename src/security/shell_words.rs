//! A small reader for `sh` command lines: enough of the grammar to say which
//! words and redirections a command has once quoting is undone.
//!
//! It never guesses. A word whose value depends on something only the shell
//! knows (a variable, the output of a command) says so in
//! [`Word::unclear`], and text it cannot follow is an error.

/// One word as the program would receive it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Word {
    /// As written, for messages and for telling `if` from `"if"`.
    pub raw: String,
    /// With quotes, escapes and known variables resolved.
    pub text: String,
    /// Has an unquoted `*`, `?` or `[`.
    pub glob: bool,
    /// What makes `text` incomplete, if anything.
    pub unclear: Option<String>,
    /// Commands run to build this word: `$(…)`, backticks, `<(…)`.
    pub commands: Vec<String>,
    /// Plain `$name` and `${name}` uses of variables this reader has no
    /// value for. Each one also makes the word unclear.
    pub vars: Vec<VarUse>,
    /// Unclear for another reason than the variables in `vars`.
    pub other_unclear: bool,
}

/// One `$name` in a word.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct VarUse {
    /// Where in [`Word::text`] the value belongs.
    pub at: usize,
    pub name: String,
    /// Inside `"…"`: the value stays one word, whatever it holds.
    pub quoted: bool,
}

/// [`Word::unclear`] for `$?`, `$$`, `$#`, `$!` and `$((…))`.
pub(super) const NUMBER: &str = "a number only the shell knows";

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Token {
    Word(Word),
    /// The file a redirection opens.
    Redirect(Word),
    Op(&'static str),
}

/// Variables with a value known before the command runs.
pub(super) struct Vars {
    /// `None` when the command may change it.
    pub home: Option<String>,
    /// False when the command may set `PWD` itself.
    pub pwd: bool,
}

pub(super) fn tokenize(script: &str, vars: &Vars) -> Result<Vec<Token>, String> {
    let mut reader = Reader::new(script, vars);
    reader.run()?;
    Ok(reader.tokens)
}

struct Heredoc {
    /// `None` when the shell would read it another way than this reader.
    delimiter: Option<String>,
    quoted: bool,
    strip_tabs: bool,
}

/// What the next word is, when it is not an argument.
enum Operand {
    /// `> file`
    File,
    /// `<<< text`
    Text,
    /// `<< delimiter`
    Heredoc { strip_tabs: bool },
}

struct Reader<'a> {
    chars: Vec<char>,
    at: usize,
    vars: &'a Vars,
    tokens: Vec<Token>,
    word: Option<Word>,
    word_start: usize,
    operand: Option<Operand>,
    /// Where in the word's text an unquoted `{` stands.
    brace: Option<usize>,
    /// Where in the word's text `$PWD` was replaced with `.`.
    dots: Vec<usize>,
    heredocs: Vec<Heredoc>,
}

impl<'a> Reader<'a> {
    fn new(script: &str, vars: &'a Vars) -> Self {
        Self {
            chars: script.chars().collect(),
            at: 0,
            vars,
            tokens: Vec::new(),
            word: None,
            word_start: 0,
            operand: None,
            brace: None,
            dots: Vec::new(),
            heredocs: Vec::new(),
        }
    }

    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    fn skip(&mut self, count: usize) {
        self.at = (self.at + count).min(self.chars.len());
    }

    fn word(&mut self) -> &mut Word {
        if self.word.is_none() {
            self.word_start = self.at;
        }
        self.word.get_or_insert_with(Word::default)
    }

    fn push(&mut self, c: char) {
        self.word().text.push(c);
    }

    fn mark_unclear(&mut self, what: impl Into<String>) {
        let word = self.word();
        word.unclear.get_or_insert(what.into());
        word.other_unclear = true;
    }

    fn end_word(&mut self) {
        let brace = self.brace.take();
        let dots = std::mem::take(&mut self.dots);
        let Some(mut word) = self.word.take() else {
            return;
        };
        // The shell joins the lines first: `i\⏎f` is the keyword `if`.
        let raw: String = self.chars[self.word_start..self.at].iter().collect();
        word.raw = raw.replace("\\\n", "");
        if let Some(at) = brace {
            let rest = &word.text[at..];
            if rest.contains('}') && (rest.contains(',') || rest.contains("..")) {
                word.unclear
                    .get_or_insert_with(|| "a {a,b} expansion".to_string());
                word.other_unclear = true;
            }
        }
        // `$PWD/x` is `./x`, but `$PWD*` is not `.*`, and neither is `$PWD$x`.
        if dots
            .iter()
            .any(|at| !matches!(word.text[at + 1..].chars().next(), None | Some('/' | ':')))
            || (!dots.is_empty() && !word.vars.is_empty())
        {
            word.unclear.get_or_insert_with(|| "$PWD".to_string());
            word.other_unclear = true;
        }
        match self.operand.take() {
            None => self.tokens.push(Token::Word(word)),
            Some(Operand::File) => self.tokens.push(Token::Redirect(word)),
            Some(Operand::Text) => self.keep_commands(word),
            Some(Operand::Heredoc { strip_tabs }) => {
                // `<<$X` and `<<~` end at a line that says just that.
                let literal = word.unclear.is_none()
                    && !word.raw.contains(['$', '`'])
                    && !word.raw.starts_with('~');
                self.heredocs.push(Heredoc {
                    delimiter: literal.then(|| word.text.clone()),
                    quoted: word.raw.contains(['\'', '"', '\\']),
                    strip_tabs,
                });
                self.keep_commands(word);
            }
        }
    }

    /// A word that is text and not a file name: only the commands in it
    /// matter.
    fn keep_commands(&mut self, word: Word) {
        if !word.commands.is_empty() {
            self.tokens.push(Token::Redirect(Word {
                text: "/dev/null".to_string(),
                unclear: None,
                glob: false,
                vars: Vec::new(),
                other_unclear: false,
                ..word
            }));
        }
    }

    fn end_operand(&mut self) -> Result<(), String> {
        self.end_word();
        match self.operand {
            Some(_) => Err("a redirection without a file".to_string()),
            None => Ok(()),
        }
    }

    fn op(&mut self, op: &'static str) -> Result<(), String> {
        self.end_operand()?;
        self.skip(op.len());
        self.tokens.push(Token::Op(op));
        Ok(())
    }

    fn run(&mut self) -> Result<(), String> {
        while let Some(c) = self.peek(0) {
            match c {
                '\n' => {
                    self.op("\n")?;
                    self.read_heredocs()?;
                }
                ' ' | '\t' => {
                    self.end_word();
                    self.skip(1);
                }
                // Part of a word to the shell, so it can hide a `#`.
                c if c.is_ascii_control() => {
                    return Err("a control character outside quotes".to_string());
                }
                '#' if self.word.is_none() => {
                    while self.peek(0).is_some_and(|c| c != '\n') {
                        self.skip(1);
                    }
                }
                '\\' => {
                    match self.peek(1) {
                        Some('\n') => {}
                        Some(next) => self.push(next),
                        None => return Err("a trailing \\".to_string()),
                    }
                    self.skip(2);
                }
                '\'' => {
                    self.word();
                    self.skip(1);
                    while let Some(c) = self.peek(0).filter(|&c| c != '\'') {
                        self.push(c);
                        self.skip(1);
                    }
                    self.peek(0).ok_or("an unclosed quote")?;
                    self.skip(1);
                }
                '"' => {
                    self.word();
                    self.skip(1);
                    self.quoted_text(true)?;
                }
                '$' => self.dollar(false)?,
                '`' => self.backticks()?,
                '&' if self.peek(1) == Some('>') => {
                    self.end_operand()?;
                    self.skip(if self.peek(2) == Some('>') { 3 } else { 2 });
                    self.operand = Some(Operand::File);
                }
                '<' | '>' => self.redirection(c)?,
                '&' if self.peek(1) == Some('&') => self.op("&&")?,
                '|' if self.peek(1) == Some('|') => self.op("||")?,
                '&' => self.op("&")?,
                '|' => self.op("|")?,
                ';' => self.op(";")?,
                '(' => self.op("(")?,
                ')' => self.op(")")?,
                '~' => self.tilde(),
                '*' | '?' | '[' => {
                    self.word().glob = true;
                    self.push(c);
                    self.skip(1);
                }
                c => {
                    if c == '{' && self.brace.is_none() {
                        self.brace = Some(self.word().text.len());
                    }
                    self.push(c);
                    self.skip(1);
                }
            }
        }
        self.end_operand()?;
        if !self.heredocs.is_empty() {
            return Err("a here-document without its text".to_string());
        }
        Ok(())
    }

    /// `~` at the start of a word is the home directory; `~name`, `~+` and
    /// `~-` are somebody else's business. After `=` or `:` it depends on the
    /// command, so it stays as written and counts as home later.
    fn tilde(&mut self) {
        let before = self.word.as_ref().map_or("", |w| w.text.as_str());
        let first = before.is_empty();
        let starts = first || before.ends_with(['=', ':']);
        let alone = self
            .peek(1)
            .is_none_or(|c| c.is_ascii_whitespace() || "/:;&|()<>".contains(c));
        if first && self.peek(1) == Some(':') {
            // Home in some shells, a plain character in others.
            self.push('~');
            self.mark_unclear("~:");
        } else if first && alone {
            self.home("~");
        } else {
            self.push('~');
            if starts && !alone {
                self.mark_unclear("another user's home directory");
            } else if starts && self.vars.home.is_none() {
                self.mark_unclear("~");
            }
        }
        self.skip(1);
    }

    fn home(&mut self, spelled: &str) {
        match self.vars.home.clone() {
            Some(home) => self.word().text.push_str(&home),
            None => self.mark_unclear(spelled),
        }
    }

    /// `$PWD` and `$(pwd)` are `.`, where a path starts with them.
    fn working_dir(&mut self, spelled: &str) {
        let known = self.vars.pwd;
        let word = self.word();
        if known && (word.text.is_empty() || word.text.ends_with(['=', ':'])) {
            let at = word.text.len();
            word.text.push('.');
            self.dots.push(at);
        } else {
            self.mark_unclear(spelled);
        }
    }

    /// Text in which only `$`, backticks and some escapes mean anything: the
    /// rest of `"…"` (the opening quote already read), or a here-document.
    fn quoted_text(&mut self, in_quotes: bool) -> Result<(), String> {
        loop {
            match self.peek(0) {
                None if in_quotes => return Err("an unclosed quote".to_string()),
                None => return Ok(()),
                Some('"') if in_quotes => {
                    self.skip(1);
                    return Ok(());
                }
                Some('\\') => {
                    match self.peek(1) {
                        Some('\n') => {}
                        Some(c @ ('$' | '`' | '\\')) => self.push(c),
                        Some('"') if in_quotes => self.push('"'),
                        next => {
                            self.push('\\');
                            next.into_iter().for_each(|c| self.push(c));
                        }
                    }
                    self.skip(2);
                }
                Some('$') => self.dollar(true)?,
                Some('`') => self.backticks()?,
                Some(c) => {
                    self.push(c);
                    self.skip(1);
                }
            }
        }
    }

    fn dollar(&mut self, in_quotes: bool) -> Result<(), String> {
        self.word();
        // The shell joins the lines first: `$HO\⏎ME` is `$HOME`.
        let name = self.chars[self.at + 1..]
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
            .count();
        if self.peek(name + 1) == Some('\\') && self.peek(name + 2) == Some('\n') {
            return Err("a variable name split over two lines".to_string());
        }
        match self.peek(1) {
            Some('(') => {
                self.skip(2);
                let inner = self.until_paren()?;
                if let Some(sum) = inner.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                    // `$((1 + 2))` is a number. Two words side by side are
                    // not arithmetic, so that is a command after all.
                    if sum.contains([';', '"', '\'', '`', '\\', '\n', '#', '{'])
                        || sum.contains("$(")
                        || has_adjacent_names(sum)
                    {
                        return Err("a $((…)) it cannot follow".to_string());
                    }
                    self.mark_unclear(NUMBER);
                } else if inner.trim() == "pwd" {
                    self.working_dir("$(pwd)");
                } else {
                    self.mark_unclear("the output of $(…)");
                    self.word().commands.push(inner);
                }
            }
            Some('{') => {
                let start = self.at + 2;
                let len = self.chars[start..]
                    .iter()
                    .position(|&c| c == '}')
                    .ok_or("an unclosed ${")?;
                let name: String = self.chars[start..start + len].iter().collect();
                // `${x:-$(cmd)}` runs a command.
                if name.contains(['$', '`', '\'', '"', '\\', '@', '<', '>']) {
                    return Err(format!("${{{name}}}"));
                }
                // `${ cmd; }` and `${|cmd;}` run a command in newer shells.
                if name.starts_with(|c: char| c.is_whitespace() || "|(".contains(c)) {
                    return Err(format!("${{{name}}}"));
                }
                self.skip(len + 3);
                self.variable(&name, format!("${{{name}}}"), in_quotes);
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                let name: String = self.chars[self.at + 1..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
                    .collect();
                self.skip(name.len() + 1);
                self.variable(&name, format!("${name}"), in_quotes);
            }
            Some('?' | '#' | '$' | '!') => {
                self.mark_unclear(NUMBER);
                self.skip(2);
            }
            Some(c) if c.is_ascii_digit() || "*@-".contains(c) => {
                self.mark_unclear(format!("${c}"));
                self.skip(2);
            }
            Some(c @ ('\'' | '"')) if !in_quotes => return Err(format!("${c}…{c} quoting")),
            Some('[') => return Err("$[…]".to_string()),
            _ => {
                self.push('$');
                self.skip(1);
            }
        }
        Ok(())
    }

    fn variable(&mut self, name: &str, spelled: String, quoted: bool) {
        let plain = !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        match name {
            "HOME" => self.home(&spelled),
            "PWD" => self.working_dir(&spelled),
            // `${x:-y}`, `${#x}` and the like are more than a value.
            _ if !plain => self.mark_unclear(spelled),
            _ => {
                let word = self.word();
                word.unclear.get_or_insert(spelled);
                word.vars.push(VarUse {
                    at: word.text.len(),
                    name: name.to_string(),
                    quoted,
                });
            }
        }
    }

    fn backticks(&mut self) -> Result<(), String> {
        self.mark_unclear("the output of `…`");
        self.skip(1);
        let mut inner = String::new();
        loop {
            match self.peek(0).ok_or("an unclosed `")? {
                '`' => break,
                '\\' if matches!(self.peek(1), Some('`' | '\\' | '$')) => {
                    inner.extend(self.peek(1));
                    self.skip(2);
                }
                c => {
                    inner.push(c);
                    self.skip(1);
                }
            }
        }
        self.skip(1);
        self.word().commands.push(inner);
        Ok(())
    }

    /// The text up to the `)` that closes a substitution, and past it.
    fn until_paren(&mut self) -> Result<String, String> {
        let end = self.closing_paren(self.at)?;
        let inner: String = self.chars[self.at..end].iter().collect();
        // Its patterns end in `)` too, so the end is a guess.
        if inner
            .replace("\\\n", "")
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|word| word == "case")
        {
            return Err("a case inside $(…)".to_string());
        }
        self.at = end + 1;
        Ok(inner)
    }

    fn closing_paren(&self, start: usize) -> Result<usize, String> {
        let mut depth = 0usize;
        let mut i = start;
        while let Some(&c) = self.chars.get(i) {
            match c {
                '\\' => i += 1,
                '\'' => {
                    i += 1;
                    while self.chars.get(i).is_some_and(|&c| c != '\'') {
                        i += 1;
                    }
                }
                '"' => {
                    i += 1;
                    while let Some(&c) = self.chars.get(i).filter(|&&c| c != '"') {
                        if c == '\\' {
                            i += 1;
                        } else if c == '$' && self.chars.get(i + 1) == Some(&'(') {
                            i = self.closing_paren(i + 2)?;
                        }
                        i += 1;
                    }
                }
                // Their text can hold any quote or bracket.
                '<' if self.chars.get(i + 1) == Some(&'<') => {
                    return Err("a here-document inside $(…)".to_string());
                }
                '#' if i == start
                    || self.chars[i - 1].is_ascii_whitespace()
                    || ";&|()".contains(self.chars[i - 1]) =>
                {
                    return Err("a comment inside $(…)".to_string());
                }
                '(' => depth += 1,
                ')' if depth == 0 => return Ok(i),
                ')' => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        Err("an unclosed $(".to_string())
    }

    fn redirection(&mut self, c: char) -> Result<(), String> {
        // `2>file`: bare digits right before it name a descriptor.
        if self.operand.is_none()
            && self.word.is_some()
            && self.chars[self.word_start..self.at]
                .iter()
                .all(char::is_ascii_digit)
        {
            self.word = None;
        }
        // `<(cmd)` and `>(cmd)` are words that name a pipe.
        if self.peek(1) == Some('(') && self.word.is_none() {
            self.word().text.push_str("/dev/fd/63");
            self.skip(2);
            let inner = self.until_paren()?;
            self.word().commands.push(inner);
            return Ok(());
        }
        self.end_operand()?;
        let operand = match (c, self.peek(1), self.peek(2)) {
            ('<', Some('<'), Some('<')) => {
                self.skip(3);
                Operand::Text
            }
            ('<', Some('<'), dash) => {
                let strip_tabs = dash == Some('-');
                self.skip(if strip_tabs { 3 } else { 2 });
                Operand::Heredoc { strip_tabs }
            }
            // `2>&1` copies a descriptor; `>&name` opens a file.
            (_, Some('&'), _) => {
                self.skip(2);
                let len = self.chars[self.at..]
                    .iter()
                    .take_while(|c| c.is_ascii_digit() || **c == '-')
                    .count();
                let ends = self
                    .peek(len)
                    .is_none_or(|c| c.is_ascii_whitespace() || ";&|()<>".contains(c));
                if len > 0 && ends {
                    self.skip(len);
                    return Ok(());
                }
                Operand::File
            }
            (_, Some('>' | '|'), _) => {
                self.skip(2);
                Operand::File
            }
            _ => {
                self.skip(1);
                Operand::File
            }
        };
        self.operand = Some(operand);
        Ok(())
    }

    fn read_heredocs(&mut self) -> Result<(), String> {
        for doc in std::mem::take(&mut self.heredocs) {
            let delimiter = doc
                .delimiter
                .ok_or("a here-document whose end it cannot tell")?;
            let mut body = String::new();
            // Without quotes the shell joins `text\⏎END`, which then ends nothing.
            let mut joined = String::new();
            loop {
                if self.at >= self.chars.len() {
                    return Err("a here-document without its end".to_string());
                }
                let line: String = self.chars[self.at..]
                    .iter()
                    .take_while(|c| **c != '\n')
                    .collect();
                self.skip(line.chars().count() + 1);
                let line = if doc.strip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    &line
                };
                let continued =
                    !doc.quoted && line.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1;
                if continued || !joined.is_empty() {
                    joined.push_str(
                        line.strip_suffix('\\')
                            .filter(|_| continued)
                            .unwrap_or(line),
                    );
                    if line == delimiter || (!continued && joined == delimiter) {
                        return Err("a here-document whose end it cannot tell".to_string());
                    }
                    if !continued {
                        joined.clear();
                    }
                }
                if line == delimiter {
                    break;
                }
                body.push_str(line);
                body.push('\n');
            }
            // Text, not file names; but `$(…)` in it runs unless the
            // delimiter was quoted.
            if !doc.quoted {
                let mut inner = Reader::new(&body, self.vars);
                inner.quoted_text(false)?;
                if let Some(word) = inner.word.take() {
                    self.keep_commands(word);
                }
            }
        }
        Ok(())
    }
}

/// `cat file`: a name followed by another with only space between. No
/// arithmetic expression has that.
fn has_adjacent_names(text: &str) -> bool {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.windows(2).any(|pair| {
        pair[0].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && pair[1].starts_with(|c: char| c.is_ascii_alphanumeric() || "_.~$".contains(c))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(script: &str) -> Result<Vec<Token>, String> {
        tokenize(
            script,
            &Vars {
                home: Some("/home/u".to_string()),
                pwd: true,
            },
        )
    }

    fn words(script: &str) -> Vec<String> {
        read(script)
            .unwrap()
            .into_iter()
            .map(|t| match t {
                Token::Word(w) if w.unclear.is_some() => format!("?{}", w.text),
                Token::Word(w) => w.text,
                Token::Redirect(w) => format!(">{}", w.text),
                Token::Op(op) => format!("op{op}"),
            })
            .collect()
    }

    #[test]
    fn quoting_is_undone() {
        assert_eq!(
            words(r#"cat /e''tc/"pass"wd \/etc/x 'a b' "c\"d" ''"#),
            ["cat", "/etc/passwd", "/etc/x", "a b", "c\"d", ""]
        );
        assert_eq!(words("a\\\nb # c /etc"), ["ab"]);
        assert_eq!(
            words("cat ~/x $HOME/y ${HOME}z --f=~/w a~ $PWD/v \"$(pwd)/q\""),
            [
                "cat",
                "/home/u/x",
                "/home/u/y",
                "/home/uz",
                "--f=~/w",
                "a~",
                "./v",
                "./q"
            ]
        );
    }

    #[test]
    fn operators_and_redirections_need_no_spaces() {
        assert_eq!(
            words("a</etc/x>>y 2>/dev/null 2>&1 &>z >|w <>v;b&&c|d"),
            [
                "a",
                ">/etc/x",
                ">y",
                ">/dev/null",
                ">z",
                ">w",
                ">v",
                "op;",
                "b",
                "op&&",
                "c",
                "op|",
                "d"
            ]
        );
        // Only a bare number names a descriptor.
        assert_eq!(words("a x2>y '2'>z"), ["a", "x2", ">y", "2", ">z"]);
    }

    #[test]
    fn what_only_the_shell_knows_is_marked() {
        assert_eq!(
            words("a $X ${X} $(b) `c` $1 {d,e} ~root/x"),
            ["a", "?", "?", "?", "?", "?", "?{d,e}", "?~root/x"]
        );
        assert_eq!(
            words("a $((1 + 2)) x$? {} HEAD@{1}"),
            ["a", "?", "?x", "{}", "HEAD@{1}"]
        );
        assert_eq!(words("a $PWD* \"$PWD\"x"), ["a", "?.*", "?.x"]);
        for script in [
            "cat 'x",
            "cat x\\",
            "cat $HO\\\nME/x",
            "cat $\\\nHOME/x",
            "cat \"x",
            "cat $(x",
            "cat $'\\x2fetc'",
            "cat ${X:-$(b)}",
            "cat <<E\nx",
            "cat >",
            "echo $((cat link))",
            "echo $(case x in a) cat link;; esac)",
            "echo $(cat <<E\nx\nE\n)",
        ] {
            assert!(read(script).is_err(), "{script}");
        }
    }

    #[test]
    fn here_documents_are_text_but_their_commands_run() {
        assert_eq!(
            words("cat > f <<'E'\nsee /etc/x $(b) don't\nE\nc"),
            ["cat", ">f", "op\n", "c"]
        );
        for script in [
            "cat <<E\nit's \"$(cat \"/etc/x\")\"\nE\n",
            "cat <<< \"$(cat \"/etc/x\")\"",
        ] {
            let tokens = read(script).unwrap();
            assert!(
                tokens
                    .iter()
                    .any(|t| matches!(t, Token::Redirect(w) if w.commands == ["cat \"/etc/x\""])),
                "{tokens:?}"
            );
        }
    }
}
