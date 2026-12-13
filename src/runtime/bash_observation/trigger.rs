// Recognize only foreground lists of literal simple commands. Bash still parses
// and executes the original source. An unrecognized list never arms a trigger.
use std::collections::BTreeSet;

use super::LIMIT;

// Load fdflags only around the operations that need it. Command lookup must
// see a PATH program named fdflags, even when it is the selected statement.
// help checks Bash's builtin table without searching PATH or spawning a process.
const LOAD: &str = "[[ -f /usr/lib/bash/fdflags ]] && ! builtin help -d fdflags >/dev/null 2>&1 && builtin enable -f /usr/lib/bash/fdflags fdflags 2>/dev/null";
const UNLOAD: &str = "builtin enable -d fdflags || builtin enable -n fdflags";

pub(super) fn protect_records(fd: i32) -> String {
    format!(
        r#"builtin unset -v __ascout_trigger_enabled __ascout_trigger_marked
if {LOAD}; then
    if builtin fdflags -s +cloexec {fd} 2>/dev/null; then __ascout_trigger_enabled=1; fi
    {UNLOAD}
fi
if [[ ${{__ascout_trigger_enabled-}} != 1 ]]; then
    exec {fd}>&-
    builtin return 0
fi"#
    )
}

pub(super) fn trap(source: &str, offset: usize) -> Option<(String, String)> {
    let mut rest = source.trim_start_matches([' ', '\t', '\n']);
    let mut statements = Vec::new();
    while !rest.is_empty() {
        let start = source.len() - rest.len();
        let first = rest.find(|c: char| !plain(c)).unwrap_or(rest.len());
        let program = &rest[..first];
        if program.is_empty() || program.contains('=') || statements.len() == LIMIT {
            return None;
        }
        rest = &rest[first..];
        let mut words = vec![program];
        let mut redirect = false;
        loop {
            let tail = rest.trim_start_matches([' ', '\t']);
            let spaced = tail.len() != rest.len();
            rest = tail;
            if rest.is_empty()
                || rest.starts_with([';', '\n'])
                || rest.starts_with("&&")
                || rest.starts_with("||")
            {
                break;
            }
            if rest.starts_with('>') {
                let operator = if rest.starts_with(">>") { ">>" } else { ">" };
                rest = rest[operator.len()..].trim_start_matches([' ', '\t']);
                let (word, tail) = literal(rest)?;
                words.extend([operator, word]);
                rest = tail;
                redirect = true;
            } else if spaced && !redirect {
                let (word, tail) = literal(rest)?;
                words.push(word);
                rest = tail;
            } else {
                return None;
            }
        }
        let line = source[..start].bytes().filter(|&b| b == b'\n').count() + 1;
        statements.push((start, line, words));
        let conditional = rest.starts_with("&&") || rest.starts_with("||");
        if !rest.is_empty() {
            rest = rest[if conditional { 2 } else { 1 }..].trim_start_matches([' ', '\t', '\n']);
        }
        if conditional && rest.is_empty() {
            return None;
        }
    }
    let (_, line, target) = statements.iter().find(|(start, _, _)| *start == offset)?;
    // DEBUG has no column number. If two commands on the same line render
    // identically, a short circuit can make either one appear first.
    if target.iter().any(|word| matches!(*word, ">" | ">>"))
        || statements
            .iter()
            .filter(|(_, n, words)| n == line && words == target)
            .count()
            != 1
    {
        return None;
    }
    let mut checks = BTreeSet::new();
    for (start, _, words) in &statements {
        let safe_builtin = *start != offset
            && match words[0] {
                ":" | "true" | "false" | "echo" | "pwd" | "cd" => true,
                // printf -v can change variables. Limit this to string formats.
                "printf" => matches!(words.get(1), Some(&"%s" | &"'%s'" | &"'%s\\n'")),
                _ => false,
            };
        let program = words[0];
        checks.insert(format!(
            "[[ $(builtin type -t -- '{program}') == {} ]]",
            if safe_builtin {
                "@(file|builtin)"
            } else {
                "file"
            },
        ));
    }
    let checks = checks.into_iter().collect::<Vec<_>>().join(" && ");
    let target = target.join(" ").replace('\'', "'\\''");
    let script_fd = "\0script_fd";
    let records_fd = "\0records_fd";
    // Bash keeps descriptor changes made by exec. Invoking it through `builtin`
    // would restore the old descriptors when that wrapper returns.
    Some((
        format!("if ! {{ {checks}; }}; then builtin unset -v __ascout_trigger_enabled; fi"),
        format!(
            r#"
    if [[ ${{__ascout_trigger_enabled-}} == 1 && $BASH_SUBSHELL == 0 && $BASHPID == $$ ]]; then
        if [[ ${{__ascout_trigger_marked-}} == 1 ]]; then
            if [[ /proc/self/fd/{script_fd} -ef /proc/self/fd/{records_fd} ]]; then
                exec {script_fd}>&-
            fi
            builtin unset -v __ascout_trigger_marked
        fi
        if [[ $__ascout_line == {line} ]] && builtin test "${{__ascout_previous[2]}}" = '{target}' && [[ ! -L /proc/self/fd/{script_fd} ]] && {LOAD}; then
            if exec {script_fd}>&{records_fd}; then
                if builtin fdflags -s +cloexec {script_fd}; then
                    __ascout_trigger_marked=1
                else
                    exec {script_fd}>&-
                fi
            fi
            {UNLOAD}
        fi
    fi"#
        ),
    ))
}

fn plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || "_./:=,+@%-".contains(c)
}

fn literal(word: &str) -> Option<(&str, &str)> {
    let mut rest = word;
    while let Some(c) = rest.chars().next() {
        if plain(c) {
            rest = &rest[1..];
        } else if matches!(c, '\'' | '"') {
            let end = rest[1..].find(c)? + 1;
            if rest[1..end].contains(['\n', '\r', '\0'])
                || (c == '"' && rest[1..end].contains(['$', '`', '\\', '!']))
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
