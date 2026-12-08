# Build this project remotely using rbuild.toml and the current local client source.
build:
    cargo run --locked --bin rbuild -- cargo build --locked

# On macOS, provision the configured Linux host using an Apple SDK from this Mac.
# On Linux, install native worker support on the current machine.
setup:
    ./scripts/setup.sh
