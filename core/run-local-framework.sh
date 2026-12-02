#!/bin/sh
set -eu

cd "$(dirname "$0")"

cargo update --config ./local-framework.toml \
    -p esp-hal-app-framework -p esp-hal-app-framework-macros

exec cargo run --release --config ./local-framework.toml "$@"
