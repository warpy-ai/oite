#!/bin/bash
# Check the pipeline, run the bootstrap modules on the VM, compare repeated
# builds of two samples and check the native Fibonacci result against the VM.
# Neither invocation of the modular compiler builds the compiler itself.
set -eo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(dirname "$SCRIPT_DIR")"
BUILD_DIR="$PROJECT_ROOT/target/release"
VERIFY_DIR=$(mktemp -d "${TMPDIR:-/tmp}/oite_bootstrap_verify.XXXXXXXX")
OITE_BIN="$BUILD_DIR/oitec"

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m' # No Color

# ============================================================================
# Utility Functions
# ============================================================================

log_info() {
    echo -e "${BLUE}[INFO]${NC} $1"
}

log_success() {
    echo -e "${GREEN}[PASS]${NC} $1"
}

log_error() {
    echo -e "${RED}[FAIL]${NC} $1"
}

log_warn() {
    echo -e "${YELLOW}[WARN]${NC} $1"
}

log_header() {
    echo ""
    echo "=============================================="
    echo "$1"
    echo "=============================================="
}

# Ask for separate outputs so a missing second artifact cannot reuse the first.
verify_repeatable() {
    local command=$1 source=$2 dir=$3 name=$4 run
    for run in run1 run2; do
        mkdir -p "$dir/$run" || return 1
        if ! "$OITE_BIN" compiler/main.ot "$command" "$source" -o "$dir/$run/$name" \
                > "$dir/$run/compile.log" 2>&1 || [[ ! -s "$dir/$run/$name" ]]; then
            log_error "$command failed for $source ($run), see $dir/$run/compile.log"
            return 1
        fi
    done
    if ! cmp -s "$dir/run1/$name" "$dir/run2/$name"; then
        log_error "$name differs between runs"
        return 1
    fi
    log_success "Two builds of $source produced identical $name"
}

# ============================================================================
# Build Check
# ============================================================================

check_build() {
    log_header "Checking Build"

    if [[ ! -f "$OITE_BIN" ]]; then
        log_warn "Oite binary not found, building..."
        cargo build --release
    fi

    if [[ ! -f "$OITE_BIN" ]]; then
        log_error "Failed to build oite binary"
        exit 1
    fi

    log_success "Oite binary found: $OITE_BIN"
}

# ============================================================================
# Stage 1: Bytecode Determinism Verification
# ============================================================================

verify_bytecode_determinism() {
    log_header "Stage 1: Bytecode Determinism Verification"

    local stage_dir="$VERIFY_DIR/bytecode"
    mkdir -p "$stage_dir" || return 1

    log_info "Running bootstrap compiler test suite..."

    # Run the existing test suite which verifies hash determinism
    "$OITE_BIN" tests/test_pipeline.ot 2>&1 | tee "$stage_dir/test_output.log" || return 1

    # Check if the test passed
    if grep -q "Hash Match Verification: PASS" "$stage_dir/test_output.log"; then
        log_success "Bytecode determinism verified"
        return 0
    else
        log_error "Bytecode determinism test failed"
        return 1
    fi
}

# ============================================================================
# Stage 2: Bootstrap Modules on the VM
# ============================================================================

run_bootstrap_modules() {
    log_header "Stage 2: Bootstrap Modules on the VM"

    local stage_dir="$VERIFY_DIR/bootstrap_loop"
    mkdir -p "$stage_dir" || return 1

    local BOOTSTRAP_MODULES=(
        "bootstrap/types.ot"
        "bootstrap/lexer.ot"
        "bootstrap/parser.ot"
        "bootstrap/emitter.ot"
        "bootstrap/ir.ot"
        "bootstrap/ir_builder.ot"
        "bootstrap/codegen.ot"
        "bootstrap/pipeline.ot"
    )

    log_info "Running bootstrap modules on the VM..."

    local all_passed=true
    local total_bytes=0

    for module in "${BOOTSTRAP_MODULES[@]}"; do
        local basename
        basename=$(basename "$module" .ot) || return 1
        local output="$stage_dir/${basename}.log"

        if "$OITE_BIN" "$module" > "$output" 2>&1; then
            local size
            size=$(wc -c < "$output") || return 1
            total_bytes=$((total_bytes + size))
            log_info "  $basename: $size bytes"
        else
            log_error "  Failed to run $basename"
            all_passed=false
        fi
    done

    if $all_passed; then
        log_success "All bootstrap modules ran successfully"
        log_info "Total: $total_bytes bytes"
    else
        log_error "Some modules failed to run"
        return 1
    fi
}

# ============================================================================
# Stage 3: LLVM IR Determinism Verification
# ============================================================================

verify_llvm_determinism() {
    log_header "Stage 3: LLVM IR Determinism Verification"

    local stage_dir="$VERIFY_DIR/llvm"
    mkdir -p "$stage_dir" || return 1

    # Test file for LLVM IR generation
    local test_source="$stage_dir/test_source.ot"
    cat > "$test_source" << 'EOF' || return 1
function fibonacci(n) {
    if (n <= 1) {
        return n;
    }
    return fibonacci(n - 1) + fibonacci(n - 2);
}

let result = fibonacci(10);
console.log(result);
EOF

    verify_repeatable llvm "$test_source" "$stage_dir" output.ll
}

# ============================================================================
# Stage 4: Native Fibonacci vs VM
# ============================================================================

verify_native_fibonacci() {
    log_header "Stage 4: Native Fibonacci vs VM"

    local stage_dir="$VERIFY_DIR/native"
    mkdir -p "$stage_dir" || return 1

    local test_source="$stage_dir/fib.ot"
    cat > "$test_source" << 'EOF' || return 1
function fib(n) {
    if (n <= 1) { return n; }
    return fib(n - 1) + fib(n - 2);
}
console.log(fib(25));
EOF

    local ll_file="$stage_dir/fib.ll" native_output vm_output
    "$OITE_BIN" compiler/main.ot llvm "$test_source" -o "$ll_file" || return 1
    [[ -s "$ll_file" ]] || return 1
    clang "$ll_file" -lm -o "$stage_dir/fib_native" || return 1

    native_output=$("$stage_dir/fib_native") || return 1
    vm_output=$("$OITE_BIN" "$test_source") || return 1
    log_info "Native output: $native_output"
    log_info "VM output: $vm_output"
    if [[ "$native_output" != 75025 || "$vm_output" != 75025 ]]; then
        log_error "Expected Fibonacci(25) = 75025 on both backends"
        return 1
    fi
}

# ============================================================================
# Stage 5: Lexer Bytecode Determinism
# ============================================================================

verify_lexer_determinism() {
    log_header "Stage 5: Lexer Bytecode Determinism"

    verify_repeatable build bootstrap/lexer.ot "$VERIFY_DIR/lexer" lexer.bc
}

# ============================================================================
# Summary Report
# ============================================================================

generate_report() {
    log_header "Verification Summary"

    local all_passed=true result
    for result in "$@"; do
        if [[ "$result" == *": SKIP"* ]]; then
            log_warn "$result"
        elif [[ "$result" == *"PASS"* ]]; then
            log_success "$result"
        else
            log_error "$result"
            all_passed=false
        fi
    done

    echo ""

    if $all_passed; then
        log_success "All executed bootstrap checks passed"
        exit 0
    else
        log_error "Some verification stages failed"
        exit 1
    fi
}

# ============================================================================
# Main
# ============================================================================

main() {
    log_header "Oite Bootstrap Verification"
    echo "Project: $PROJECT_ROOT"
    echo "Output: $VERIFY_DIR"
    cd "$PROJECT_ROOT"

    local results=()

    # Run verification stages
    check_build

    if verify_bytecode_determinism; then
        results+=("Bytecode Determinism: PASS")
    else
        results+=("Bytecode Determinism: FAIL")
    fi

    if run_bootstrap_modules; then
        results+=("Bootstrap modules on the VM: PASS")
    else
        results+=("Bootstrap modules on the VM: FAIL")
    fi

    if verify_llvm_determinism; then
        results+=("LLVM IR Determinism: PASS")
    else
        results+=("LLVM IR Determinism: FAIL")
    fi

    if ! command -v clang >/dev/null; then
        results+=("Native Fibonacci: SKIP (clang not found)")
    elif verify_native_fibonacci; then
        results+=("Native Fibonacci: PASS")
    else
        results+=("Native Fibonacci: FAIL")
    fi

    if verify_lexer_determinism; then
        results+=("Lexer bytecode determinism: PASS")
    else
        results+=("Lexer bytecode determinism: FAIL")
    fi

    generate_report "${results[@]}"
}

# Run main
main "$@"
