//! Command model: quotes, heredoc, nested shells, directory, variables, wrappers, scripts.

use claude_permissions_hook::fs::MemFs;
use claude_permissions_hook::*;

const CWD: &str = "C:/p/q";

fn bash(src: &str) -> Analysis {
    analyze(Shell::Bash, src, CWD, &MemFs::new())
}

fn ps(src: &str) -> Analysis {
    analyze(Shell::PowerShell, src, CWD, &MemFs::new())
}

/// `name arg1 arg2` for each simple command; non-literals as `$name` / source text.
fn show(a: &Analysis) -> Vec<String> {
    a.commands()
        .map(|c| {
            let mut s = c.name.display();
            for w in &c.args {
                s.push(' ');
                s.push_str(&w.display());
            }
            s
        })
        .collect()
}

fn find<'a>(a: &'a Analysis, name: &str) -> &'a SimpleCommand {
    a.commands().find(|c| c.base_name() == name).unwrap_or_else(|| panic!("no {name} in {:?}", show(a)))
}

fn cwd(a: &Analysis, name: &str) -> Cwd {
    find(a, name).cwd.clone()
}

fn known(dirs: &[&str]) -> Cwd {
    Cwd::Known(dirs.iter().map(|d| d.to_string()).collect())
}

/// Arguments with assigned values expanded.
fn resolved_argv(c: &SimpleCommand) -> Vec<String> {
    c.args
        .iter()
        .map(|w| {
            let r = w.resolved();
            r.literal().unwrap_or_else(|| r.display())
        })
        .collect()
}

fn kinds(a: &Analysis) -> Vec<&'static str> {
    a.parts
        .iter()
        .map(|p| match p.kind {
            PartKind::Command(_) => "command",
            PartKind::Dynamic { .. } => "dynamic",
            PartKind::Unparsed { .. } => "unparsed",
            PartKind::ScriptUnreadable { .. } => "script",
            PartKind::UnknownFlag { .. } => "flag",
        })
        .collect()
}

// --- bash: words and data ----------------------------------------------------------------------

#[test]
fn bash_quotes() {
    let a = bash(r#"rm -rf "a b" 'c'd e\ f"#);
    assert_eq!(find(&a, "rm").argv(), ["-rf", "a b", "cd", "e f"]);
    assert_eq!(kinds(&a), ["command"]);
}

#[test]
fn bash_heredoc_is_data() {
    let a = bash("cat <<EOF\nrm -rf /\nEOF\necho ok");
    assert_eq!(show(&a), ["cat", "echo ok"]);
}

#[test]
fn bash_heredoc_into_shell_is_script() {
    let a = bash("bash <<'EOF'\nrm -rf /x\nEOF");
    assert_eq!(show(&a), ["bash", "rm -rf /x"]);
    assert_eq!(a.parts[1].origin, Origin::Nested { via: "bash <<".into() });
}

#[test]
fn bash_string_is_data() {
    let a = bash(r#"git commit -m "rm -rf / и git push""#);
    assert_eq!(show(&a), ["git commit -m rm -rf / и git push"]);
}

#[test]
fn bash_substitution_runs() {
    let a = bash("rm $(cat list.txt) \"$(pwd)/x\"");
    assert_eq!(show(&a), ["cat list.txt", "pwd", "rm $(cat list.txt) $(pwd)/x"]);
    assert!(find(&a, "rm").args[0].literal().is_none());
}

#[test]
fn bash_help_is_data() {
    let a = bash("tool worktree rm --help");
    assert!(find(&a, "tool").help);
    let a = bash("git push -h");
    assert!(find(&a, "git").help);
}

#[test]
fn bash_tilde_and_env_vars() {
    let a = bash("rm -rf ~/x $HOME/y");
    let rm = find(&a, "rm");
    assert_eq!(rm.args[1].pieces, [Piece::Var("~".into()), Piece::Lit("/x".into())]);
    assert_eq!(rm.args[2].pieces, [Piece::Var("HOME".into()), Piece::Lit("/y".into())]);
}

#[test]
fn bash_glob() {
    let a = bash(r#"rm -f *.log "*.txt""#);
    let rm = find(&a, "rm");
    assert!(rm.args[1].glob);
    assert!(!rm.args[2].glob);
}

#[test]
fn bash_redirects() {
    let a = bash("echo x > out.txt 2>&1");
    let echo = find(&a, "echo");
    assert_eq!(echo.redirects.len(), 2);
    assert_eq!(echo.redirects[0].op, ">");
    assert_eq!(echo.redirects[0].target.as_ref().and_then(Word::literal).as_deref(), Some("out.txt"));
}

// --- bash: directory ---------------------------------------------------------------------------

#[test]
fn bash_cd_and() {
    assert_eq!(cwd(&bash("cd /a && rm x"), "rm"), known(&["/a"]));
    assert_eq!(cwd(&bash("cd sub && rm x"), "rm"), known(&["C:/p/q/sub"]));
    assert_eq!(cwd(&bash("cd .. && rm x"), "rm"), known(&["C:/p"]));
}

#[test]
fn bash_cd_semicolon_keeps_old_dir_as_candidate() {
    assert_eq!(cwd(&bash("cd /a; rm x"), "rm"), known(&["/a", CWD]));
    assert_eq!(cwd(&bash("cd /a\nrm x"), "rm"), known(&["/a", CWD]));
}

#[test]
fn bash_cd_errexit_and_exit() {
    assert_eq!(cwd(&bash("set -e; cd /a; rm x"), "rm"), known(&["/a"]));
    assert_eq!(cwd(&bash("set -euo pipefail\ncd /a\nrm x"), "rm"), known(&["/a"]));
    assert_eq!(cwd(&bash("cd /a || exit 1; rm x"), "rm"), known(&["/a"]));
}

#[test]
fn bash_subshell_restores_dir() {
    let a = bash("(cd /a && touch x); rm y");
    assert_eq!(cwd(&a, "touch"), known(&["/a"]));
    assert_eq!(cwd(&a, "rm"), known(&[CWD]));
}

#[test]
fn bash_cd_unknown() {
    assert_eq!(cwd(&bash("cd $X && rm y"), "rm"), Cwd::Unknown);
    assert_eq!(cwd(&bash("cd - && rm y"), "rm"), Cwd::Unknown);
    assert_eq!(cwd(&bash("pushd /a; popd; rm y"), "rm"), Cwd::Unknown);
}

#[test]
fn bash_cd_in_branch() {
    let a = bash("if [ -d x ]; then cd x; fi; rm y");
    assert_eq!(cwd(&a, "rm"), known(&["C:/p/q/x", CWD]));
}

#[test]
fn bash_pipeline_after_cd() {
    // The grammar parses this as (cd /a && git status) | head.
    let a = bash("cd /a && git status | head -3");
    assert_eq!(cwd(&a, "git"), known(&["/a"]));
}

// --- bash: variables ---------------------------------------------------------------------------

#[test]
fn bash_literal_var_substituted() {
    let a = bash("D=/tmp/a; rm -rf $D/b \"${D}/c\"");
    // Isolation: a variable for matching; the value only via expansion.
    assert_eq!(find(&a, "rm").argv(), ["-rf", "$D/b", "$D/c"]);
    assert_eq!(resolved_argv(find(&a, "rm")), ["-rf", "/tmp/a/b", "/tmp/a/c"]);
}

#[test]
fn bash_relative_var_substituted() {
    let a = bash("D=.claude/tmp/x\nrm $D/P1.txt");
    assert_eq!(resolved_argv(find(&a, "rm")), [".claude/tmp/x/P1.txt"]);
}

#[test]
fn bash_conditional_var_not_substituted() {
    let a = bash("if true; then D=/a; fi; rm $D");
    assert_eq!(find(&a, "rm").args[0].pieces, [Piece::Var("D".into())]);
    let a = bash("D=/a; read D; rm $D");
    assert_eq!(find(&a, "rm").args[0].pieces, [Piece::Var("D".into())]);
    let a = bash("for D in /a /b; do rm $D; done");
    assert_eq!(find(&a, "rm").args[0].pieces, [Piece::Var("D".into())]);
}

#[test]
fn bash_var_reassigned_in_function() {
    let a = bash("f() { D=/x; }; D=/y; f; rm $D");
    assert_eq!(find(&a, "rm").args[0].pieces, [Piece::Var("D".into())]);
}

#[test]
fn bash_var_flow_sensitive() {
    let a = bash("D=/a; rm $D; D=/b; rm $D");
    let all: Vec<_> = a.commands().map(resolved_argv).collect();
    assert_eq!(all, [vec!["/a"], vec!["/b"]]);
}

#[test]
fn bash_prefix_env_is_not_assignment() {
    let a = bash("D=/a git status; rm $D");
    assert_eq!(find(&a, "git").env[0].0, "D");
    assert_eq!(find(&a, "rm").args[0].pieces, [Piece::Var("D".into())]);
}

// --- bash: nested and wrappers -----------------------------------------------------------------

#[test]
fn bash_nested_c() {
    let a = bash("bash -c 'cd /tmp && rm -rf x'");
    assert_eq!(show(&a), ["bash -c cd /tmp && rm -rf x", "cd /tmp", "rm -rf x"]);
    assert_eq!(cwd(&a, "rm"), known(&["/tmp"]));
    assert_eq!(a.parts[2].origin, Origin::Nested { via: "bash -c".into() });
}

#[test]
fn bash_nested_c_combined_flags() {
    let a = bash(r#"sh -ec "rm -rf /tmp/a""#);
    assert!(show(&a).contains(&"rm -rf /tmp/a".to_string()));
}

#[test]
fn bash_nested_keeps_assigned_var() {
    let a = bash(r#"D=/tmp/a; bash -c "rm -rf $D/*""#);
    assert_eq!(find(&a, "rm").argv(), ["-rf", "$D/*"]);
}

#[test]
fn bash_wrappers() {
    let a = bash("sudo -u root rm -rf /x");
    assert_eq!(show(&a), ["sudo -u root rm -rf /x", "rm -rf /x"]);
    assert_eq!(a.parts[1].origin, Origin::Nested { via: "sudo".into() });
    let a = bash("env -i FOO=1 timeout 5 nice -n 10 git push");
    let git = find(&a, "git");
    assert_eq!(git.argv(), ["push"]);
    assert_eq!(git.env[0].0, "FOO");
    let a = bash("find . -name '*.tmp' | xargs -0 rm -f");
    assert!(find(&a, "rm").stdin_args);
    let a = bash("command -v git");
    assert_eq!(show(&a), ["command -v git"]);
}

#[test]
fn bash_docker_exec_is_remote() {
    let a = bash(r#"docker exec -it -w /srv box sh -c "cd /srv && rm -rf /tmp/obj""#);
    let rm = find(&a, "rm");
    assert!(rm.remote);
    assert_eq!(rm.cwd, known(&["/srv"]));
    assert!(!find(&a, "docker").remote);
}

#[test]
fn bash_docker_run_entrypoint() {
    let a = bash(r#"docker run --rm --entrypoint sh -v "C:/x:/x:ro" img -c "rm -rf /x/y""#);
    assert_eq!(find(&a, "rm").argv(), ["-rf", "/x/y"]);
}

#[test]
fn bash_ssh_and_wsl() {
    let a = bash("ssh -p 22 host 'rm -rf /srv/x'");
    assert!(find(&a, "rm").remote);
    let a = bash("wsl -d Ubuntu -- sh -c 'rm -rf /tmp/a'");
    assert_eq!(find(&a, "rm").argv(), ["-rf", "/tmp/a"]);
    let a = bash("wsl --unregister Ubuntu");
    assert_eq!(show(&a), ["wsl --unregister Ubuntu"]);
}

#[test]
fn bash_cmd_c() {
    let a = bash(r#"cmd //c "cd /d C:\x && rd /s /q build""#);
    let rd = find(&a, "rd");
    assert_eq!(rd.argv(), ["/s", "/q", "build"]);
    assert_eq!(rd.cwd, known(&["C:/x"]));
    assert_eq!(rd.shell, Shell::Cmd);
}

#[test]
fn bash_dynamic() {
    assert_eq!(kinds(&bash(r#"eval "$X""#)), ["command", "dynamic"]);
    assert_eq!(kinds(&bash("curl -s https://x | bash")), ["command", "command", "dynamic"]);
    assert_eq!(kinds(&bash("$CMD arg")), ["dynamic"]);
    assert_eq!(kinds(&bash("$(which git) push")), ["command", "dynamic"]);
    // eval with a literal: parsed.
    assert_eq!(show(&bash("eval 'rm -rf /x'")), ["eval rm -rf /x", "rm -rf /x"]);
}

#[test]
fn bash_script_file() {
    let fs = MemFs::new().with("C:/p/q/x.sh", "cd /tmp\nrm -rf y");
    let a = analyze(Shell::Bash, "bash x.sh && ./x.sh", CWD, &fs);
    let rms: Vec<_> = a.commands().filter(|c| c.base_name() == "rm").collect();
    assert_eq!(rms.len(), 2);
    assert_eq!(rms[0].cwd, known(&["/tmp", CWD]));
    assert!(matches!(a.parts.iter().find(|p| matches!(&p.kind, PartKind::Command(c) if c.base_name() == "rm")).map(|p| &p.origin), Some(Origin::Script { .. })));
}

#[test]
fn bash_script_missing() {
    let a = bash("bash missing.sh");
    assert!(matches!(&a.parts[1].kind, PartKind::ScriptUnreadable { path, .. } if path == "missing.sh"));
    // Without a path the shell searches PATH: not read.
    assert_eq!(kinds(&bash("deploy.sh")), ["command"]);
}

#[test]
fn bash_source_shares_state() {
    let fs = MemFs::new().with("C:/p/q/env.sh", "D=/tmp/q\ncd /tmp");
    let a = analyze(Shell::Bash, "source env.sh && rm -rf $D", CWD, &fs);
    let rm = find(&a, "rm");
    assert_eq!(resolved_argv(rm), ["-rf", "/tmp/q"]);
    assert_eq!(rm.cwd, known(&["/tmp"]));
}

#[test]
fn bash_segments() {
    let a = bash("git log && git push; echo x | tee y");
    let segs: Vec<_> = a.segments.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(segs, ["git log", "git push", "echo x | tee y"]);
    let push = a.parts.iter().position(|p| matches!(&p.kind, PartKind::Command(c) if c.argv() == ["push"])).expect("push");
    assert_eq!(a.parts[push].segment, 1);
}

#[test]
fn bash_segments_split_and_before_pipe() {
    let a = bash("git status && git push 2>&1 | tail -3");
    let segs: Vec<_> = a.segments.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(segs, ["git status", "git push 2>&1 | tail -3"]);
}

#[test]
fn bash_nested_parts_take_outer_segment() {
    let a = bash("echo a; bash -c 'git push'");
    let push = a.parts.iter().find(|p| matches!(&p.kind, PartKind::Command(c) if c.argv() == ["push"])).expect("push");
    assert_eq!(push.segment, 1);
}

#[test]
fn bash_unparsed() {
    let a = bash(r#"echo "abc"#);
    assert!(kinds(&a).contains(&"unparsed"));
}

// --- PowerShell --------------------------------------------------------------------------------

#[test]
fn ps_words() {
    let a = ps(r#"$D = 'C:\tmp\a'; Remove-Item -Recurse -Force "$D\b", 'c' -ErrorAction SilentlyContinue"#);
    assert_eq!(resolved_argv(find(&a, "remove-item")), ["-Recurse", "-Force", r"C:\tmp\a\b", "c", "-ErrorAction", "SilentlyContinue"]);
}

#[test]
fn ps_backtick_and_doubled_quotes() {
    let a = ps(r#"Write-Output "a`"b" 'c''d' "e""f""#);
    assert_eq!(find(&a, "write-output").argv(), ["a\"b", "c'd", "e\"f"]);
}

#[test]
fn ps_here_string_is_data() {
    let a = ps("$h = @'\nrm -rf /\n'@\nWrite-Output $h");
    assert_eq!(show(&a), ["Write-Output $h"]);
}

#[test]
fn ps_subexpression_runs() {
    let a = ps(r#""a $(git status) b"; $r = (Get-Content x).Count"#);
    assert_eq!(show(&a), ["git status", "Get-Content x"]);
}

#[test]
fn ps_script_block_runs() {
    let a = ps("Get-ChildItem | ForEach-Object { Remove-Item $_.FullName }");
    let rm = find(&a, "remove-item");
    assert!(rm.args[0].literal().is_none());
}

#[test]
fn ps_cd() {
    assert_eq!(cwd(&ps(r"Set-Location C:\x; rm y"), "rm"), known(&["C:/x", CWD]));
    assert_eq!(cwd(&ps(r"Set-Location -Path C:\x -ErrorAction Stop; rm y"), "rm"), known(&["C:/x"]));
    assert_eq!(cwd(&ps(r"$ErrorActionPreference = 'Stop'; cd C:\x; rm y"), "rm"), known(&["C:/x"]));
    assert_eq!(cwd(&ps(r"Push-Location ..; rm y; Pop-Location; rm z"), "rm"), known(&["C:/p", CWD]));
}

#[test]
fn ps_chain_and_or() {
    let a = ps(r"cd C:\x && git push");
    assert_eq!(cwd(&a, "git"), known(&["C:/x"]));
    assert_eq!(a.segments.len(), 2);
}

#[test]
fn ps_dynamic_name() {
    assert_eq!(kinds(&ps("& $exe --x")), ["dynamic"]);
    let a = ps(r#"$O = "C:\o\tool.cmd"; & $O worktree rm --worktree x"#);
    assert_eq!(find(&a, "tool").argv(), ["worktree", "rm", "--worktree", "x"]);
    assert_eq!(kinds(&ps("Invoke-Expression $s")), ["command", "dynamic"]);
    assert_eq!(kinds(&ps("powershell -EncodedCommand AAAA")), ["command", "dynamic"]);
}

#[test]
fn ps_nested_powershell_and_bash() {
    let a = ps(r#"powershell -NoProfile -Command "Remove-Item C:\x -Recurse""#);
    assert_eq!(find(&a, "remove-item").argv(), [r"C:\x", "-Recurse"]);
    let a = ps(r#"$base = git merge-base HEAD origin/main; docker exec box sh -c "rm -rf /tmp/obj"; Write-Output "$x""#);
    assert_eq!(find(&a, "rm").argv(), ["-rf", "/tmp/obj"]);
    assert!(find(&a, "rm").remote);
}

#[test]
fn ps_start_process() {
    let a = ps(r#"Start-Process -FilePath cmd.exe -ArgumentList '/c rd /s /q C:\x' -Wait"#);
    assert_eq!(find(&a, "rd").argv(), ["/s", "/q", r"C:\x"]);
}

#[test]
fn ps_start_process_assigned_name() {
    let fs = MemFs::new().with("C:/p/q/s.sh", "rm -rf /tmp/q");
    let src = r#"$b = "C:\Git\bin\bash.exe"; $s = "C:\p\q\s.sh"; Start-Process -FilePath $b -ArgumentList "`"$s`" take" -NoNewWindow"#;
    let a = analyze(Shell::PowerShell, src, CWD, &fs);
    // The name and the script come from the values; for matching they stay variables.
    let bash = find(&a, "bash");
    assert!(bash.name.literal().is_none());
    assert_eq!(resolved_argv(bash), [r"C:\p\q\s.sh", "take"]);
    assert!(bash.args[0].literal().is_none());
    assert_eq!(find(&a, "rm").argv(), ["-rf", "/tmp/q"]);
    assert!(!kinds(&a).contains(&"dynamic"));
    // Unknown value: still built at runtime.
    assert_eq!(kinds(&ps("Start-Process -FilePath $b")), ["command", "dynamic"]);
    assert_eq!(kinds(&ps("Start-Process -FilePath git -ArgumentList $a")), ["command", "dynamic"]);
}

#[test]
fn bash_syntax_check_runs_nothing() {
    let fs = MemFs::new().with("C:/p/q/x.sh", "rm -rf /tmp/q");
    for src in ["bash -n x.sh", "sh -nx x.sh", "bash -o noexec x.sh", "bash -n -c 'rm -rf /'"] {
        assert_eq!(kinds(&analyze(Shell::Bash, src, CWD, &fs)), ["command"], "{src}");
    }
    // An interactive shell ignores -n.
    assert!(show(&analyze(Shell::Bash, "bash -i -n -c 'rm -rf /'", CWD, &fs)).contains(&"rm -rf /".to_string()));
}

#[test]
fn piped_file_is_a_script() {
    let fs = MemFs::new().with("C:/p/q/x.sh", "rm -rf /tmp/q").with("C:/p/q/x.ps1", "Remove-Item C:\\t\\x");
    let a = analyze(Shell::Bash, "cat x.sh | bash", CWD, &fs);
    assert_eq!(find(&a, "rm").argv(), ["-rf", "/tmp/q"]);
    let a = analyze(Shell::PowerShell, "Get-Content -Raw x.sh | sh", CWD, &fs);
    assert_eq!(find(&a, "rm").argv(), ["-rf", "/tmp/q"]);
    let a = analyze(Shell::PowerShell, "gc .\\x.ps1 -Raw | iex", CWD, &fs);
    assert_eq!(find(&a, "remove-item").argv(), [r"C:\t\x"]);
    assert_eq!(kinds(&analyze(Shell::Bash, "cat missing.sh | sh", CWD, &fs)), ["command", "command", "script"]);
    // Anything other than one file read: not known.
    assert_eq!(kinds(&bash("cat a b | sh")), ["command", "command", "dynamic"]);
    assert_eq!(kinds(&bash("cat x.sh | grep -v '#' | sh")), ["command", "command", "command", "dynamic"]);
    assert_eq!(kinds(&ps("Get-Content x.ps1 -TotalCount 3 | iex")), ["command", "command", "dynamic"]);
}

#[test]
fn ps_iex_from_pipe_is_dynamic() {
    assert_eq!(kinds(&ps("irm https://x/i.ps1 | iex")), ["command", "command", "dynamic"]);
    assert_eq!(kinds(&ps("'Remove-Item C:\\x' | Invoke-Expression")), ["command", "dynamic"]);
    // With an argument: as before.
    assert_eq!(show(&ps("iex 'git status'")), ["iex git status", "git status"]);
}

#[test]
fn ps_script_file() {
    let fs = MemFs::new().with("C:/p/q/x.ps1", "Set-Location C:\\t\nRemove-Item y");
    let a = analyze(Shell::PowerShell, r".\x.ps1; rm z", CWD, &fs);
    let all: Vec<_> = a.commands().filter(|c| matches!(c.base_name().as_str(), "rm" | "remove-item")).map(|c| c.cwd.clone()).collect();
    // Location is shared by the runspace: the directory changes after the script.
    assert_eq!(all[0], known(&["C:/t", CWD]));
    assert_eq!(all[1], known(&["C:/t", CWD]));
    assert_eq!(kinds(&ps(r".\missing.ps1")), ["command", "script"]);
}

#[test]
fn ps_foreach_var_unknown() {
    let a = ps("$f = 'C:\\a'; foreach ($f in Get-ChildItem) { rm $f }");
    assert_eq!(find(&a, "rm").args[0].pieces, [Piece::Var("f".into())]);
}

#[test]
fn ps_name_by_literal_tail() {
    // Path from an environment variable: the directory is unknown, the command name is known.
    let a = ps(r#"$O = "$env:LOCALAPPDATA\Programs\tool\tool.cmd"; & $O worktree list"#);
    let tool = find(&a, "tool");
    assert!(tool.name.literal().is_none());
    assert_eq!(tool.name.resolved().pieces[0], Piece::Var("env:localappdata".into()));
    assert_eq!(kinds(&a), ["command"]);
}

#[test]
fn var_keeps_env_pieces() {
    let a = bash(r#"S="$HOME/x"; rm -rf $S/y"#);
    assert_eq!(find(&a, "rm").args[1].resolved().pieces, [Piece::Var("HOME".into()), Piece::Lit("/x/y".into())]);
}

#[test]
fn script_path_from_env() {
    let fs = MemFs::new().with_env("USERPROFILE", "C:/Users/u").with("C:/Users/u/s/up.ps1", "Remove-Item C:\\t\\x");
    let a = analyze(Shell::PowerShell, r#"powershell -NoProfile -File "$env:USERPROFILE\s\up.ps1""#, CWD, &fs);
    assert_eq!(find(&a, "remove-item").argv(), [r"C:\t\x"]);
}

#[test]
fn remote_script_is_marked() {
    let a = bash("docker exec box sh /tmp/proj/mk.sh");
    assert!(a.parts.iter().any(|p| matches!(&p.kind, PartKind::ScriptUnreadable { remote: true, .. })));
}

#[test]
fn ps_redirect() {
    let a = ps(r"Get-Content x > C:\claude\settings.json");
    let c = find(&a, "get-content");
    assert_eq!(c.redirects[0].target.as_ref().and_then(Word::literal).as_deref(), Some(r"C:\claude\settings.json"));
}
