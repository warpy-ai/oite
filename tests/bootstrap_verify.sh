#!/usr/bin/env bash
# Test the verifier's decisions independently of the compiler under test.
# Run with bash tests/bootstrap_verify.sh.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/oite-check.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/scripts" "$work/target/release" "$work/bin"
cp "$root/scripts/bootstrap_verify.sh" "$work/scripts/"
cd "$work"
export TMPDIR="$work" PATH="$work/bin:$PATH"

cat > target/release/oitec <<'EOF'
#!/usr/bin/env bash
case "$1" in
    tests/test_pipeline.ot)
        echo 'Hash Match Verification: PASS'
        if [[ $fault == pipeline ]]; then exit 1; fi
        ;;
    compiler/main.ot)
        out=${5:-${3%.ot}.ll}
        if [[ $fault == missing && $2 == llvm ]]; then exit 0; fi
        if [[ $fault == stale && $2 == build && -f "$TMPDIR/$fault/compiled" ]]; then exit 0; fi
        if [[ $2 == build ]]; then touch "$TMPDIR/$fault/compiled"; fi
        echo "$2" > "$out"
        if [[ $fault == mismatch && $2 == llvm ]]; then echo "$out" >> "$out"; fi
        if [[ $fault == failed && $2 == build ]]; then exit 1; fi
        ;;
    */fib.ot) echo 75025 ;;
esac
EOF

cat > bin/clang <<'EOF'
#!/usr/bin/env bash
if [[ $fault == clang ]]; then exit 1; fi
while [[ $1 != -o ]]; do shift; done
printf '%s\n' '#!/usr/bin/env bash' 'if [[ $fault == native ]]; then echo 750250; else echo 75025; fi' > "$2"
chmod +x "$2"
EOF
chmod +x target/release/oitec bin/clang

for fault in none pipeline missing mismatch failed stale clang native; do
    export fault
    mkdir "$fault"
    (
        cd "$fault"
        status=0
        bash ../scripts/bootstrap_verify.sh > result.log 2>&1 || status=$?
        if [[ $fault == none ]]; then
            test "$status" -eq 0
            grep -q 'Native output: 75025' result.log
        else
            case "$fault" in
                pipeline) stage='Bytecode Determinism' ;;
                missing|mismatch) stage='LLVM IR Determinism' ;;
                failed|stale) stage='Lexer bytecode determinism' ;;
                clang|native) stage='Native Fibonacci' ;;
            esac
            if [[ $status -eq 0 ]] || ! grep -Fq "$stage: FAIL" result.log; then
                echo "Expected $stage to fail for $fault" >&2
                cat result.log >&2
                exit 1
            fi
        fi
    )
done
