// Recognize only foreground lists of literal simple commands. Bash still parses
// and executes the original source. An unrecognized list never arms a trigger.
use std::collections::BTreeSet;

use super::LIMIT;

pub(super) fn trap(source: &str, offset: usize, token: &str) -> Option<(String, String)> {
    if token.len() != 32 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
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
    let marker = format!("__ascout_exec_{token}");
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
    // Set the marker while Bash is still running the DEBUG trap, before it
    // forks. Only this statement's exec receives it. Every other outer DEBUG
    // event removes it, including after a failed attempt to launch the program.
    let target = target.join(" ").replace('\'', "'\\''");
    Some((
        format!(
            "builtin unset -v __ascout_trigger_enabled {marker}\nif {checks}; then __ascout_trigger_enabled=1; fi"
        ),
        format!(
            r#"
    if [[ ${{__ascout_trigger_enabled-}} == 1 && $BASH_SUBSHELL == 0 && $BASHPID == $$ ]]; then
        builtin unset -v {marker}
        if [[ $__ascout_line == {line} ]] && builtin test "${{__ascout_previous[2]}}" = '{target}'; then
            builtin export {marker}=1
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
