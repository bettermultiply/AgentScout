from ascout_policy.guards import is_readonly_bash


def test_readonly_bash_accepts_read_only_commands():
    for command in (
        "cd /workspace && grep -n foo a.py | head -n 20",
        "sed -n '1,50p' a.py",
        "sed --quiet -- '1p' a.py",
        "sed --silent '1p' a.py",
        "git status && git log --oneline -3",
        "find . -type f | sort",
    ):
        assert is_readonly_bash(command)


def test_readonly_bash_rejects_side_effects_and_unsafe_syntax():
    for command in (
        "git status > status.txt",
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
