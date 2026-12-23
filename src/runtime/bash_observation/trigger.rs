// Read simple commands in shell lists without executing or rewriting
// the source. Decline syntax whose DEBUG rendering we cannot distinguish.
pub(super) fn trap(source: &str, offset: usize) -> Option<(usize, String)> {
    let target_line = source
        .get(..offset)?
        .bytes()
        .filter(|&byte| byte == b'\n')
        .count()
        + 1;
    let mut rest = source;
    let mut line = 1;
    let mut depth = 0_usize;
    let mut after_pipe = false;
    let mut target_pipeline = false;
    let mut target = None;
    let mut renderings = Vec::new();
    while !rest.is_empty() {
        rest = horizontal_space(rest);
        if rest.is_empty() {
            break;
        }
        if rest.starts_with('#') {
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
        } else if let Some(tail) = rest.strip_prefix('\n') {
            if target_pipeline && (after_pipe || depth != 0) {
                return None;
            }
            target_pipeline = false;
            line += 1;
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix('(') {
            depth += 1;
            after_pipe = false;
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix(')') {
            depth = depth.checked_sub(1)?;
            rest = tail;
        } else if let Some(op) = ["&&", "||", "|&", "|", ";", "&"]
            .into_iter()
            .find(|op| rest.starts_with(op) && !rest.starts_with("&>"))
        {
            after_pipe = op.starts_with('|') && op != "||";
            if depth == 0 && !after_pipe {
                target_pipeline = false;
            }
            rest = &rest[op.len()..];
        } else {
            let start = source.len() - rest.len();
            let (mut rendered, tail, heredoc) = simple_command(rest)?;
            if let Some(delimiter) = heredoc {
                if start == offset || target_pipeline {
                    return None;
                }
                rest = tail.strip_prefix('\n')?;
                loop {
                    line += 1;
                    let (row, next) = rest.split_once('\n').unwrap_or((rest, ""));
                    rest = next;
                    if row == delimiter {
                        line += 1;
                        break;
                    }
                    if rest.is_empty() {
                        return None;
                    }
                }
                after_pipe = false;
                continue;
            }
            if tail.starts_with("|&") {
                rendered.push_str(" 2>&1");
            }
            if start == offset && depth == 0 && !after_pipe {
                target = Some(rendered.clone());
                target_pipeline = tail.starts_with('|') && !tail.starts_with("||");
            }
            if line == target_line {
                renderings.push(rendered);
            }
            after_pipe = false;
            rest = tail;
        }
    }
    let target = target?;
    // DEBUG provides no column; a short circuit can change which copy runs.
    (depth == 0 && renderings.iter().filter(|text| **text == target).count() == 1)
        .then_some((target_line, target))
}

pub(super) fn mark(line: usize, target: &str, fd: i32) -> String {
    // FUNCNAME has no element at top level. Its length expansion would
    // raise an unbound-variable error there after a prefix such as `set -u`.
    let target = target.replace('\'', "'\\''");
    format!(
        r#"if [[ $BASH_SUBSHELL == 0 && $BASHPID == $$ && ! ${{FUNCNAME[0]+set}} && ! ${{__ascout_triggered-}} && $__ascout_line == {line} ]] && builtin test "${{__ascout_previous[2]}}" = '{target}'; then
        __ascout_triggered=1
        builtin printf 1 >&{fd} 2>/dev/null
        builtin read -u {fd} -n 1 2>/dev/null || :
        exec {fd}<&-
    fi"#
    )
}

fn horizontal_space(text: &str) -> &str {
    text.trim_start_matches([' ', '\t'])
}

fn simple_command(mut rest: &str) -> Option<(String, &str, Option<&str>)> {
    let mut words = Vec::new();
    let mut redirects = Vec::new();
    let mut heredoc = None;
    while !rest.is_empty() && !rest.starts_with([';', '\n', '|', '(', ')', '#']) {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if let Some(delimiter) = rest[digits..]
            .strip_prefix("<<")
            .filter(|s| !s.starts_with('<'))
        {
            // A quoted identifier is an opaque heredoc delimiter. Do not
            // interpret its body as Bash source or select this command.
            let (word, tail) = literal(horizontal_space(delimiter))?;
            let quote = word.chars().next()?;
            let name = word.strip_prefix(quote)?.strip_suffix(quote)?;
            if heredoc.is_some() || !matches!(quote, '\'' | '"') || !identifier(name) {
                return None;
            }
            heredoc = Some(name);
            rest = tail;
        } else if let Some((redirect, tail)) = redirect(rest, digits) {
            redirects.push(redirect);
            rest = tail;
        } else if rest.starts_with('&') && !rest.starts_with("&>") {
            break;
        } else {
            let (word, tail) = literal(rest)?;
            if words.is_empty()
                && matches!(
                    word,
                    "if" | "then"
                        | "elif"
                        | "else"
                        | "fi"
                        | "case"
                        | "esac"
                        | "for"
                        | "select"
                        | "while"
                        | "until"
                        | "do"
                        | "done"
                        | "function"
                        | "time"
                        | "coproc"
                        | "[["
                        | "{"
                        | "}"
                )
            {
                return None;
            }
            if word.starts_with('{') && word.ends_with('}') && tail.starts_with(['<', '>']) {
                return None; // Bash's variable-FD redirection syntax.
            }
            words.push(word);
            rest = tail;
        }
        // A # immediately following a token belongs to that word, not a comment.
        if rest.starts_with('#') {
            return None;
        }
        rest = horizontal_space(rest);
    }
    if words.is_empty() && redirects.is_empty() && heredoc.is_none() {
        return None;
    }
    // These can create additional top-level DEBUG events absent from the
    // source being scanned (eval does so even without functrace).
    let program = words
        .iter()
        .filter(|word| {
            !word
                .split_once('=')
                .is_some_and(|(name, _)| identifier(name))
        })
        .map(|word| word.replace(['\'', '"'], ""))
        .find(|word| !matches!(word.as_str(), "builtin" | "command" | "--" | "-p"));
    if program.as_deref().is_some_and(|name| {
        name.contains(['$', '*', '?', '[', '{'])
            || matches!(name, "eval" | "source" | "." | "alias")
    }) {
        return None;
    }
    // Bash prints all words (including assignments) before its redirection list.
    let mut rendered = words.join(" ");
    for redirect in redirects {
        if !rendered.is_empty() {
            rendered.push(' ');
        }
        rendered.push_str(&redirect);
    }
    Some((rendered, rest, heredoc))
}

fn redirect(rest: &str, digits: usize) -> Option<(String, &str)> {
    let operator = ["<<<", "&>>", "&>", ">>", ">&", "<&", ">|", "<>", ">", "<"]
        .into_iter()
        .find(|op| rest[digits..].starts_with(op))?;
    let operand = horizontal_space(&rest[digits + operator.len()..]);
    let (word, tail) = literal(operand)?;
    let default = if operator.starts_with('<') { 0 } else { 1 };
    let fd: i32 = if digits == 0 {
        default
    } else {
        rest[..digits].parse().ok()?
    };
    let rendered = match operator {
        "&>>" | "&>" if digits == 0 => format!("{operator} {word}"),
        "&>>" | "&>" => return None,
        ">&" | "<&" if word == "-" => format!("{fd}>&-"),
        ">&" | "<&" => {
            let number: i32 = word
                .parse()
                .ok()
                .filter(|_| word.bytes().all(|b| b.is_ascii_digit()))?;
            format!("{fd}{operator}{number}")
        }
        _ if fd == default => format!("{operator} {word}"),
        _ => format!("{fd}{operator} {word}"),
    };
    Some((rendered, tail))
}

fn identifier(word: &str) -> bool {
    let mut bytes = word.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

fn literal(word: &str) -> Option<(&str, &str)> {
    let mut rest = word;
    while let Some(c) = rest.chars().next() {
        if c.is_alphanumeric() || "_./:=,+@%-*?[]{}".contains(c) {
            rest = &rest[c.len_utf8()..];
        } else if c == '$' {
            let tail = &rest[1..];
            // Only unquoted expansions whose end cannot conceal an operator.
            let end = match tail.as_bytes().first()? {
                b'{' => {
                    let closing = tail.find('}')?;
                    if !identifier(&tail[1..closing]) {
                        return None;
                    }
                    closing + 1
                }
                b'?' | b'$' | b'#' | b'@' | b'*' | b'!' | b'-' | b'0'..=b'9' => 1,
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => tail
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count(),
                _ => return None,
            };
            rest = &tail[end..];
        } else if matches!(c, '\'' | '"') {
            let end = rest[1..].find(c)? + 1;
            if rest[1..end].contains(['\n', '\r', '\0'])
                || (c == '"'
                    && (rest[1..end].contains(['`', '\\', '!'])
                        || rest[1..end].contains("$(")
                        || rest[1..end]
                            .split_once("${")
                            .is_some_and(|(_, tail)| !tail.contains('}'))))
            {
                return None;
            }
            rest = &rest[end + 1..];
        } else {
            break;
        }
    }
    (rest.len() < word.len()).then(|| word.split_at(word.len() - rest.len()))
}

#[cfg(test)]
mod tests {
    use super::trap;

    #[test]
    fn renders_bash_simple_commands() {
        let prefix = "false || ( echo 'a|b' | cat ) | cat >/dev/null; ";
        for (source, expected) in [
            ("pytest", "pytest"),
            ("pytest  2>&1 | tail -30", "pytest 2>&1"),
            (
                "TMPDIR=/dev/shm FOO=bar pytest 'a b' \"c d\"",
                "TMPDIR=/dev/shm FOO=bar pytest 'a b' \"c d\"",
            ),
            (
                "FOO=bar pytest 2>& 01 'a b' 1>/dev/null",
                "FOO=bar pytest 'a b' 2>&1 > /dev/null",
            ),
            (
                "pytest >>file 2>errs &>/dev/null",
                "pytest >> file 2> errs &> /dev/null",
            ),
        ] {
            assert_eq!(
                trap(&format!("{prefix}{source}"), prefix.len()),
                Some((1, expected.into()))
            );
        }
    }

    #[test]
    fn renders_real_verification_targets() {
        for (prefix, source, line, expected) in [
            (
                "mkdir -p .test-tmp/tmp\n",
                r#"TMPDIR="$PWD/.test-tmp/tmp" python -m pytest --basetemp "$PWD/.test-tmp/pytest" tests/test_ext_autosummary.py"#,
                2,
                r#"TMPDIR="$PWD/.test-tmp/tmp" python -m pytest --basetemp "$PWD/.test-tmp/pytest" tests/test_ext_autosummary.py"#,
            ),
            (
                "grep -rn --include=*.py 'test' src/{lib.rs,main.rs}; ",
                "cargo test --lib runtime::backends::filesystem >/dev/null 2>&1",
                1,
                "cargo test --lib runtime::backends::filesystem > /dev/null 2>&1",
            ),
            (
                "printf '中文' >/dev/null; ",
                "cargo test --lib runtime::backends::filesystem 2>&1 | tail -40",
                1,
                "cargo test --lib runtime::backends::filesystem 2>&1",
            ),
            (
                "true <<<\"hi\"; ",
                "true >|/dev/null",
                1,
                "true >| /dev/null",
            ),
        ] {
            assert_eq!(
                trap(&format!("{prefix}{source}"), prefix.len()),
                Some((line, expected.into()))
            );
        }
    }

    #[test]
    fn declines_ambiguous_and_unrecognized_targets() {
        for (source, offset) in [
            ("pytest && pytest", 10),
            (
                "grep --include=*.py x; echo ---; git log -1; echo ---",
                "grep --include=*.py x; echo ---; git log -1; ".len(),
            ),
            (
                "true && true;\ntrue && true",
                "true && true;\ntrue && ".len(),
            ),
            (
                "cache_dir=$(mktemp -d) && pytest",
                "cache_dir=$(mktemp -d) && ".len(),
            ),
            (
                "pytest 2>&01 && pytest 2>&1 | tail",
                "pytest 2>&01 && ".len(),
            ),
            ("pytest \\\n -q", 0),
            ("pytest |\n tail", 0),
            ("pytest | ( cat;\n cat )", 0),
            ("eval 'pytest'; pytest", "eval 'pytest'; ".len()),
            ("pytest 2>\"$(name)\"", 0),
            ("pytest <<EOF\nx\nEOF", 0),
            ("echo x | pytest", 9),
            ("( pytest )", 2),
            ("echo pytest", 5),
        ] {
            assert_eq!(trap(source, offset), None, "{source}");
        }
        assert_eq!(trap("pytest\npytest", 7), Some((2, "pytest".into())));
    }
}
