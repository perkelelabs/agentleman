bindir := env("BINDIR", env("HOME") / ".local/bin")
binary := bindir / "agentleman"

# List the recipes
default:
    @just --list

# Build the release binary
build:
    cargo build --release

# Run the unit tests
test:
    cargo test

# Check formatting and lints, then run the tests
check: fmt-check lint test

# Format the sources
fmt:
    cargo fmt

# Fail if the sources are not formatted
fmt-check:
    cargo fmt --check

# Run clippy (warnings do not fail the recipe)
lint:
    cargo clippy --all-targets

# Install the binary to BINDIR (default ~/.local/bin)
install-bin: build
    install -Dm755 target/release/agentleman {{ binary }}

# Install the binary, the systemd user daemon and the agent lifecycle hooks
install: install-bin
    {{ binary }} install

# Remove the daemon, the hooks and the binary
uninstall:
    -{{ binary }} uninstall
    rm -f {{ binary }}

# Show sensors, daemon state and agent bookkeeping
status:
    {{ binary }} --status

# Build the release binary in a Podman container (no host Rust toolchain)
podman-build:
    podman build -t agentleman-builder .
    podman run --rm -v "$PWD:/src:Z" agentleman-builder cargo build --release

# Remove the build output
clean:
    cargo clean
