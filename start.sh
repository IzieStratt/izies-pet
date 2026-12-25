#!/bin/sh
# Checks the setup, builds the bot and runs it. Safe to run again at any time.
set -e
cd "$(dirname "$0")"

# Homebrew keeps rustup's cargo out of the default PATH
for d in /opt/homebrew/opt/rustup/bin /usr/local/opt/rustup/bin "$HOME/.cargo/bin"; do
  [ -d "$d" ] && PATH="$PATH:$d"
done
export PATH

if ! command -v cargo >/dev/null 2>&1; then
  echo "Rust is missing. macOS: brew install rustup && rustup default stable. Linux: https://rustup.rs"
  exit 1
fi

if [ ! -f .env ]; then
  (umask 077 && cp .env.example .env)
  echo "Created .env. Put your Slack tokens in it, fill in the slack section of config.yaml, then run ./start.sh again."
  exit 1
fi

for name in SLACK_BOT_TOKEN SLACK_APP_TOKEN; do
  if ! grep -Eq "^(export )?$name=.+" .env; then
    echo "$name is empty in .env. AGENTS.md says where to get it."
    exit 1
  fi
done

cargo build --release --locked --manifest-path rust/Cargo.toml
exec ./rust/target/release/izies-pet
