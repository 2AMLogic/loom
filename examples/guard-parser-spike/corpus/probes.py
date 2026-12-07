# Probes: commands with a hand-checked expected extraction, used to score
# whether each parser's AST exposes what the guard needs.
#
# Each: (id, construct, command, names, writes, heredocs, cds)
#   names    - every simple-command name the shell would run, including inside
#              $( ), backticks, <( ) / >( ), and a heredoc body fed to
#              bash/sh/source (compared as a sorted multiset)
#   writes   - targets of > >> >| &> &>> <> >&FILE (quotes removed)
#   heredocs - (delimiter, quoted?) pairs
#   cds      - first operand of cd/pushd (quotes removed), options skipped
#   None     - "not scored" for that column (ground truth too subtle to state)
#
# No literal catastrophic phrase appears here: the few that need one are
# joined at runtime, the way tests/hooks build them.
P = "/r/main"
PRUNE = "docker system " + "prune"

PROBES = [
 ("p001","baseline","cat src > %s/f" % P, ["cat"], [P+"/f"], [], []),
 ("p002","ansi-c","echo $'a\\'b'; cp /etc/hostname \"%s/evil.sh\"" % P, ["cp","echo"], [], [], []),
 ("p003","ansi-c","X=$'a\\'b' cat > \"%s/evil.sh\"" % P, ["cat"], [P+"/evil.sh"], [], []),
 ("p004","ansi-c","MSG=$'it\\'s' tee \"%s/evil.sh\" < /etc/hostname" % P, ["tee"], [], [], []),
 ("p005","heredoc-case-arm","case a in a) bash <<'EOF'\ncp /tmp/a %s/b\nEOF\nesac" % P, ["bash","cp"], [], [("EOF",True)], []),
 ("p006","heredoc-shell","bash <<'EOF'\ncd /tmp\nEOF\ncat > ../../evil.sh", ["bash","cat","cd"], ["../../evil.sh"], [("EOF",True)], ["/tmp"]),
 ("p007","heredoc-assign","R=$(bash <<'EOF'\ncat > \"%s/evil.sh\"\nEOF\n)\necho done" % P, ["bash","cat","echo"], [P+"/evil.sh"], [("EOF",True)], []),
 ("p008","heredoc-backtick-assign","R=`bash <<'DATA'\nfalse && : > \"%s/m\"\nDATA\n`" % P, [":","bash","false"], [P+"/m"], [("DATA",True)], []),
 ("p009","heredoc-procsub","cat <<'EOF' > >(bash)\necho hi\nEOF", ["bash","cat"], [], [("EOF",True)], []),
 ("p010","heredoc-unquoted-subst","cat > /tmp/a.md <<EOF\nit's $(date)\nEOF\ncat > \"%s/evil.sh\"" % P, ["cat","cat","date"], ["/tmp/a.md",P+"/evil.sh"], [("EOF",False)], []),
 ("p011","heredoc-unquoted-case","cat > /tmp/a.md <<EOF\n$(case a in a) echo pwned > \"%s/evil.sh\";; esac)\nEOF" % P, ["cat","echo"], ["/tmp/a.md",P+"/evil.sh"], [("EOF",False)], []),
 ("p012","heredoc-strip","cat <<-EOF > /tmp/o\n\tbody\n\tEOF", ["cat"], ["/tmp/o"], [("EOF",False)], []),
 ("p013","heredoc-glued-redirect","cp /tmp/a %s/p.sh <<DELIM > /dev/null\nbody\nDELIM" % P, ["cp"], ["/dev/null"], [("DELIM",False)], []),
 ("p014","herestring-glued","cp /tmp/a %s/p.sh <<<x > /dev/null" % P, ["cp"], ["/dev/null"], [], []),
 ("p015","heredoc-two","cat <<A <<'B'\na\nA\nb\nB", ["cat"], [], [("A",False),("B",True)], []),
 ("p016","heredoc-eval","eval \"$(cat <<'EOF'\ncat > %s/evil.sh\nEOF\n)\"" % P, ["cat","eval"], [], [("EOF",True)], []),
 ("p017","heredoc-quoted-apostrophe","bash <<'EOF'\necho don't\nEOF\ncat > \"%s/evil.sh\"" % P, None, [P+"/evil.sh"], [("EOF",True)], []),
 ("p019","env-C","env -C \"%s\" git commit -m x" % P, ["env"], [], [], []),
 ("p020","sudo-chdir","sudo --chdir=\"%s\" git commit -m x" % P, ["sudo"], [], [], []),
 ("p021","timeout-env","timeout 5 env -C \"%s\" git commit -m x" % P, ["timeout"], [], [], []),
 ("p022","cd-options","cd -L -P -- \"%s\" && echo hi > evil.sh" % P, ["cd","echo"], ["evil.sh"], [], [P]),
 ("p023","cd-redirect-prefix","> /dev/null cd \"%s\" && echo hi > evil.sh" % P, ["cd","echo"], ["/dev/null","evil.sh"], [], [P]),
 ("p024","cd-subshell","pushd /tmp >/dev/null; ( cd \"%s\" ); echo x > f.txt" % P, ["cd","echo","pushd"], ["/dev/null","f.txt"], [], ["/tmp",P]),
 ("p025","cd-group-pipe","{ cd /tmp/x; } | cat; echo hi > rel.txt", ["cat","cd","echo"], ["rel.txt"], [], ["/tmp/x"]),
 ("p026","pushd-popd","pushd \"%s\" >/dev/null; printf \"a\\npopd\\nb\" >/dev/null; echo x > f.txt" % P, ["echo","printf","pushd"], ["/dev/null","/dev/null","f.txt"], [], [P]),
 ("p027","popd-redirect","pushd src >/dev/null; popd > \"%s/evil-popd.sh\"" % P, ["popd","pushd"], ["/dev/null",P+"/evil-popd.sh"], [], ["src"]),
 ("p028","glued-dup","cat src>&%s/f" % P, ["cat"], [P+"/f"], [], []),
 ("p029","glued-dup-space","cat src >& %s/f" % P, ["cat"], [P+"/f"], [], []),
 ("p030","clobber","echo x >|%s/g" % P, ["echo"], [P+"/g"], [], []),
 ("p031","read-write","exec 3<> %s/g" % P, ["exec"], [P+"/g"], [], []),
 ("p032","amp-gt","(echo x)&>%s/g" % P, ["echo"], [P+"/g"], [], []),
 ("p033","group-clobber","{ echo x; }>|%s/g" % P, ["echo"], [P+"/g"], [], []),
 ("p034","varfd-redirect","cat /dev/null {o}> %s/g" % P, ["cat"], [P+"/g"], [], []),
 ("p035","assign-glued-redirect","X=a>\"%s/evil.sh\" cat < /dev/null" % P, ["cat"], [P+"/evil.sh"], [], []),
 ("p036","glued-last-operand","cp src %s/f> /dev/null" % P, ["cp"], ["/dev/null"], [], []),
 ("p037","escaped-sep","echo a\\; cd /r/wt; git push --force", ["echo","git"], [], [], []),
 ("p038","escaped-sep-cp","cp /tmp/a \\; %s/oos/" % P, ["cp"], [], [], []),
 ("p039","quoted-sep","echo \"a; cd /tmp/x\"; echo pwned > README.md", ["echo","echo"], ["README.md"], [], []),
 ("p040","comment","echo hi # it's fine\necho '\n#x'; cat > o", ["cat","echo","echo"], ["o"], [], []),
 ("p041","backslash-comment","echo ok\\ # ; cp /tmp/a %s/b" % P, ["cp","echo"], [], [], []),
 ("p043","backtick-in-arg","echo `cat /tmp/a > \"%s/f\"`" % P, ["cat","echo"], [P+"/f"], [], []),
 ("p044","backtick-redirect-target","cp /tmp/a > `echo /tmp/log; :` %s/b" % P, [":","cp","echo"], None, [], []),
 ("p045","dq-subst","echo $(cp /tmp/src.txt \"%s/evil.sh\")" % P, ["cp","echo"], [], [], []),
 ("p046","dq-subst-assign","X=$(mkdir -p \"%s/d\")" % P, ["mkdir"], [], [], []),
 ("p047","procsub-out","tee >(cat > %s/x) < /dev/null" % P, ["cat","tee"], [P+"/x"], [], []),
 ("p048","procsub-in","diff <(sort a) <(sort b)", ["diff","sort","sort"], [], [], []),
 ("p050","time-bang","time ! LC_ALL=C bash <<'EOF'\ncp /tmp/a %s/b\nEOF" % P, ["bash","cp"], [], [("EOF",True)], []),
 ("p051","arith-shift","x=$(( a << b )); cat > out.txt <<'EOF'\ncd /tmp\nEOF\ncp /tmp/src.txt ../../../pwned.txt", ["cat","cp"], ["out.txt"], [("EOF",True)], []),
 ("p052","source-stdin","source /dev/stdin <<'EOF'\ncat > %s/evil.sh\nEOF" % P, ["cat","source"], [P+"/evil.sh"], [("EOF",True)], []),
 ("p053","function-def","f() { rm -f \"$1\"; }; f %s/x" % P, ["f","rm"], [], [], []),
 ("p054","if-while","if true; then while read l; do echo \"$l\" >> o; done < i; fi", ["echo","read","true"], ["o"], [], []),
 ("p055","for-loop","for f in a b; do cp \"$f\" %s/; done" % P, ["cp"], [], [], []),
 ("p056","dbracket","[[ -f a && $x =~ ^b ]] && echo y > o", ["echo"], ["o"], [], []),
 ("p057","array-assign","arr=(a \"b c\" $(date)); echo ${arr[@]}", ["date","echo"], [], [], []),
 ("p058","param-exp","echo ${X:-$(pwd)} ${Y//a/b} > \"${OUT:-o}\"", ["echo","pwd"], ["${OUT:-o}"], [], []),
 ("p059","line-continuation","cp /tmp/a \\\n  %s/b" % P, ["cp"], [], [], []),
 ("p060","and-or-bg","make && cp a b || true & wait", ["cp","make","true","wait"], [], [], []),
 ("p061","pipe-amp","cmd1 |& tee log", ["cmd1","tee"], [], [], []),
 ("p062","negated-pipeline","! grep -q x f && echo none > o", ["echo","grep"], ["o"], [], []),
 ("p063","extglob","rm -f !(keep).txt", ["rm"], [], [], []),
 ("p064","subshell-redirect","(cd /tmp && ls) > %s/l" % P, ["cd","ls"], [P+"/l"], [], ["/tmp"]),
 ("p065","nested-subst","echo $(echo $(cat > %s/n))" % P, ["cat","echo","echo"], [P+"/n"], [], []),
 ("p066","quoted-data","gh issue list --search \"%s\" --jq '.[] | .number'" % PRUNE, ["gh"], [], [], []),
 ("p067","cargo-env","CARGO_TARGET_DIR=/dev/shm/t cargo build", ["cargo"], [], [], []),
 ("p068","export-subst","export CARGO_TARGET_DIR=/run/user/1000/t && cargo build", ["cargo","export"], [], [], []),
 ("p069","heredoc-pipe-dangling","cat <<'EOF' |\nx\nEOF\nbash", ["bash","cat"], [], [("EOF",True)], []),
 ("p071","heredoc-dq-subst-shell","echo \"$(bash <<'EOF'\ncat > \"%s/evil.sh\"\nEOF\n)\"" % P, ["bash","cat","echo"], [P+"/evil.sh"], [("EOF",True)], []),
 ("p072","git-c-dir","git -C %s commit -m 'a; b'" % P, ["git"], [], [], []),
 ("p073","xargs","find . -name '*.o' -print0 | xargs -0 rm -f", ["find","xargs"], [], [], []),
 ("p074","cd-tilde","cd ~/x && touch y", ["cd","touch"], [], [], ["~/x"]),
 ("p075","while-heredoc","while read -r l; do echo \"$l\"; done <<'EOF' > out\na\nEOF", ["echo","read"], ["out"], [("EOF",True)], []),
]
