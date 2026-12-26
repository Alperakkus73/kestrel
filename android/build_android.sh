#!/usr/bin/env bash
set -euo pipefail

# Kestrel Android Build Script
# Compiles the pure-Rust `kestrel-android` JNI engine for Android ABIs,
# stages `libkestrel_android.so` into `app/src/main/jniLibs/<abi>/`,
# and builds the Kotlin Material 3 APK via Gradle.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
ANDROID_DIR="${SCRIPT_DIR}"
JNILIBS_DIR="${ANDROID_DIR}/app/src/main/jniLibs"

ANDROID_API="${ANDROID_API:-26}"
RUST_PROFILE="release-android"
GRADLE_TASK="assembleDebug"
BUILD_ABIS="all"
SKIP_RUST=0
STRIP_SO=1

usage() {
    cat <<'EOF'
Usage: ./build_android.sh [options]

Options:
  --abi <all|arm64-v8a|x86_64>   Target Android ABI(s) to compile (default: all)
  --rust-debug                   Build Rust cdylib in debug profile (default: release-android)
  --apk-release                  Run Gradle :app:assembleRelease (default: assembleDebug)
  --skip-rust                    Skip Rust cross-compilation and run Gradle only
  --no-strip                     Do not strip debug symbols from libkestrel_android.so
  -h, --help                     Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --abi)
            BUILD_ABIS="${2:?missing value for --abi}"
            shift 2
            ;;
        --rust-debug)
            RUST_PROFILE="debug"
            STRIP_SO=0
            shift
            ;;
        --apk-release)
            GRADLE_TASK="assembleRelease"
            shift
            ;;
        --skip-rust)
            SKIP_RUST=1
            shift
            ;;
        --no-strip)
            STRIP_SO=0
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            usage
            exit 1
            ;;
    esac
done

export ANDROID_HOME="${ANDROID_HOME:-/opt/android-sdk}"
if [[ ! -d "${ANDROID_HOME}" ]]; then
    echo "ERROR: ANDROID_HOME not found at ${ANDROID_HOME}" >&2
    exit 1
fi

if [[ -z "${ANDROID_NDK_HOME:-}" ]]; then
    if [[ -d "${ANDROID_HOME}/ndk" ]]; then
        LATEST_NDK="$(ls -1 "${ANDROID_HOME}/ndk" | sort -V | tail -n 1)"
        if [[ -n "${LATEST_NDK}" ]]; then
            export ANDROID_NDK_HOME="${ANDROID_HOME}/ndk/${LATEST_NDK}"
        fi
    fi
fi

if [[ "${SKIP_RUST}" -eq 0 ]]; then
    if [[ -z "${ANDROID_NDK_HOME:-}" || ! -d "${ANDROID_NDK_HOME}" ]]; then
        echo "ERROR: Android NDK not found under ${ANDROID_HOME}/ndk. Install via sdkmanager." >&2
        exit 1
    fi

    HOST_TAG="linux-x86_64"
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64|Darwin-x86_64) HOST_TAG="darwin-x86_64" ;;
        Linux-x86_64) HOST_TAG="linux-x86_64" ;;
    esac

    NDK_BIN="${ANDROID_NDK_HOME}/toolchains/llvm/prebuilt/${HOST_TAG}/bin"
    if [[ ! -d "${NDK_BIN}" ]]; then
        echo "ERROR: NDK LLVM toolchain not found at ${NDK_BIN}" >&2
        exit 1
    fi

    AARCH64_CC="${NDK_BIN}/aarch64-linux-android${ANDROID_API}-clang"
    AARCH64_CXX="${NDK_BIN}/aarch64-linux-android${ANDROID_API}-clang++"
    X86_64_CC="${NDK_BIN}/x86_64-linux-android${ANDROID_API}-clang"
    X86_64_CXX="${NDK_BIN}/x86_64-linux-android${ANDROID_API}-clang++"
    LLVM_AR="${NDK_BIN}/llvm-ar"
    LLVM_STRIP="${NDK_BIN}/llvm-strip"

    export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="${AARCH64_CC}"
    export CARGO_TARGET_AARCH64_LINUX_ANDROID_AR="${LLVM_AR}"
    export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="${CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384"
    export CC_aarch64_linux_android="${AARCH64_CC}"
    export CXX_aarch64_linux_android="${AARCH64_CXX}"
    export AR_aarch64_linux_android="${LLVM_AR}"

    export CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER="${X86_64_CC}"
    export CARGO_TARGET_X86_64_LINUX_ANDROID_AR="${LLVM_AR}"
    export CARGO_TARGET_X86_64_LINUX_ANDROID_RUSTFLAGS="${CARGO_TARGET_X86_64_LINUX_ANDROID_RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384"
    export CC_x86_64_linux_android="${X86_64_CC}"
    export CXX_x86_64_linux_android="${X86_64_CXX}"
    export AR_x86_64_linux_android="${LLVM_AR}"

    CARGO_FLAGS=(-p kestrel-android --lib)
    if [[ "${RUST_PROFILE}" == "release" ]]; then
        CARGO_FLAGS+=(--release)
    elif [[ "${RUST_PROFILE}" != "debug" ]]; then
        CARGO_FLAGS+=(--profile "${RUST_PROFILE}")
    fi

    build_target() {
        local rust_target="$1"
        local android_abi="$2"

        echo "==> Building kestrel-android (${RUST_PROFILE}) for ${rust_target} (${android_abi})..."
        (cd "${REPO_ROOT}" && cargo build "${CARGO_FLAGS[@]}" --target "${rust_target}")

        local src_so="${REPO_ROOT}/target/${rust_target}/${RUST_PROFILE}/libkestrel_android.so"
        local dst_dir="${JNILIBS_DIR}/${android_abi}"
        local dst_so="${dst_dir}/libkestrel_android.so"

        if [[ ! -f "${src_so}" ]]; then
            echo "ERROR: Expected compiled library not found at ${src_so}" >&2
            exit 1
        fi

        mkdir -p "${dst_dir}"
        cp "${src_so}" "${dst_so}"
        if [[ "${STRIP_SO}" -eq 1 && -x "${LLVM_STRIP}" ]]; then
            "${LLVM_STRIP}" --strip-unneeded "${dst_so}" || true
        fi
        ls -lh "${dst_so}"
    }

    case "${BUILD_ABIS}" in
        all)
            build_target "aarch64-linux-android" "arm64-v8a"
            build_target "x86_64-linux-android" "x86_64"
            ;;
        arm64-v8a)
            build_target "aarch64-linux-android" "arm64-v8a"
            ;;
        x86_64)
            build_target "x86_64-linux-android" "x86_64"
            ;;
        *)
            echo "ERROR: Unsupported --abi '${BUILD_ABIS}' (expected all, arm64-v8a, or x86_64)" >&2
            exit 1
            ;;
    esac
fi

echo "==> Running Gradle :app:${GRADLE_TASK}..."
GRADLE_CMD="gradle"
if [[ -x "${ANDROID_DIR}/gradlew" ]]; then
    GRADLE_CMD="${ANDROID_DIR}/gradlew"
fi

(cd "${ANDROID_DIR}" && "${GRADLE_CMD}" ":app:${GRADLE_TASK}" --no-daemon)

echo "==> Build complete! Output APKs:"
find "${ANDROID_DIR}/app/build/outputs/apk" -name "*.apk" -exec ls -lh {} + 2>/dev/null || true
