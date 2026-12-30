from ascout_policy.guards import is_readonly_bash


def test_readonly_bash_accepts_read_only_commands():
    for command in (
        "cd /workspace && grep -n foo a.py | head -n 20",
        "sed -n '1,50p' a.py",
        "sed --quiet -- '1p' a.py",
        "sed --silent '1p' a.py",
        "git status && git log --oneline -3",
        "find . -type f | sort",
        # Harmless stderr/devnull redirections and semicolon-chained reads
        "grep -rn foo src/ 2>/dev/null | head -30",
        "grep -rn foo src/ 2> /dev/null | head -30",
        "sed -n '1,20p' a.py 2>&1 | head",
        "sed -n '1,20p' a.py 1>&2",
        "sed -n '1,20p' a.py; grep -n bar b.py",
        "sed -n '1,2p;5,6p' a.py 2>/dev/null; grep -n bar b.py",
        "grep -rn 'verbose' pylint/ 2>/dev/null | head -30; ls pylint/config 2>/dev/null",
        "cd /workspace 2>/dev/null; grep -rn 'nargs' pylint/ | head",
        "git branch --list 2>/dev/null",
        "which python3 >/dev/null",
        "which python3 1>/dev/null",
        "which python3 > /dev/null",
        "grep -n 'a > b' a.py",
        'grep -n "a > b" a.py',
    ):
        assert is_readonly_bash(command), command


def test_readonly_bash_rejects_side_effects_and_unsafe_syntax():
    for command in (
        "git status > status.txt",
        "grep foo a.py > out.txt",
        "grep foo a.py >> out.txt",
        "grep foo a.py 1> out.txt",
        "grep foo a.py 2> err.log",
        "grep foo a.py &> out.txt",
        "grep foo a.py &>/dev/null",
        "grep foo a.py <> out.txt",
        "grep foo a.py >| out.txt",
        "grep foo a.py 2>/dev/null.txt",
        "grep foo a.py 2>/dev/null > out.txt",
        'echo "2>/dev/null" > out.txt',
        "cat <<EOF\nhi\nEOF",
        "cat <<< hi",
        "cat <(pytest -q)",
        "echo hi >(cat)",
        "grep foo a.py | tee out.txt",
        'grep "$(id)" a.py',
        'grep "`id`" a.py',
        "grep `id` a.py",
        "echo hi 2>/dev/null; pytest -q",
        "2>/dev/null",
        "sed '1,20p' a.py",
        "sed -- '1p' -n",
        "sed -i 's/a/b/' a.py",
        "sed -n -i.bak '1p' a.py",
        "sed -ni '1p' a.py",
        "sed -n -ni '1p' a.py",
        "sed -n -in '1p' a.py",
        "sed -n --in-place '1p' a.py",
        "sed -n --in-place=.bak '1p' a.py",
        "sed -n --in-pla=.bak '1p' a.py",
        "sort -o a.py a.py",
        "sort -oa.py a.py",
        "sort -roa.py a.py",
        "sort --output a.py a.py",
        "sort --output=a.py a.py",
        "sort --out=a.py a.py",
        "find . -delete",
        "find . -fls out.txt",
        "find . -fprint out.txt",
        "git branch new-branch",
        "git branch --delete old",
        "git branch -c old new",
        "git diff --output=out.txt",
        "git log --output out.txt",
        "sed -n '1w out.txt' a.py",
        "sed -n '1e rm -rf .' a.py",
        "sed -n 's/a/b/w out.txt' a.py",
        "python -c 'print(1)'",
        "curl https://example.com",
        "rm a.py",
        "git checkout -- a.py",
        "echo $(pwd)",
    ):
        assert not is_readonly_bash(command), command


def test_readonly_bash_rejects_unknown_compound_segments():
    assert not is_readonly_bash("pwd && pytest -q")
    assert not is_readonly_bash("git branch -d old")
    assert not is_readonly_bash("")
