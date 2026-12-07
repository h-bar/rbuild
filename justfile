# Build this project remotely using rbuild.toml and the current local client source.
build:
    cargo run --locked --bin rbuild -- cargo build --locked
