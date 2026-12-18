#!/bin/sh
# build.sh
#   Builds the static crab binary that the benchmark copies into task containers, in a
#   rust:alpine container so that no musl toolchain is needed on the host.
#   Arguments: none.
#   Output: the binary at build/bench/crab in this repository; cargo's registry and build
#   output are kept under build/bench/cargo and build/bench/target between runs.
#   Exit status: 0 when the binary was built, otherwise the status of docker or cargo.
set -eu
repository=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$repository/build/bench"
docker run --rm \
  -v "$repository:/src" -w /src \
  -e CARGO_HOME=/src/build/bench/cargo \
  -e CARGO_TARGET_DIR=/src/build/bench/target \
  -e OWNER="$(id -u):$(id -g)" \
  rust:alpine sh -c '
    apk add --no-cache musl-dev gcc g++ make cmake perl linux-headers >/dev/null &&
    cargo build --release -p omc --locked;
    status=$?;
    chown -R "$OWNER" /src/build/bench/cargo /src/build/bench/target;
    exit $status'
cp "$repository/build/bench/target/release/crab" "$repository/build/bench/crab"
