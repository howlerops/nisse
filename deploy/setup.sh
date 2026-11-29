#!/usr/bin/env bash
# Prepares a fresh Ubuntu 24.04 (or Debian 13+) machine to run the engine against Alpaca paper.
# See docs/runbooks/paper-run.md.
#
# Usage, as root, from a clean checkout of this repository at /opt/nisse:
#   git clone https://github.com/howlerops/nisse /opt/nisse
#   sudo /opt/nisse/deploy/setup.sh
#
# What it does. Each step is skipped when already done, so it can be run again; note that a
# second run executes this checkout's scripts as root, and after the first run the checkout
# belongs to the engine's user, so run it again only on a checkout you trust:
#   1. sets the time zone to UTC (the schedule in deploy/crontab is written in UTC);
#   2. installs Postgres, a C/C++ toolchain, git and curl with apt;
#   3. adds swap when the machine has less than 4 GB of memory (the build needs it);
#   4. creates the user `nisse`, which owns the checkout and runs everything;
#   5. creates the database `nisse`, applies the migrations and creates the engine's login;
#   6. writes /etc/nisse/nisse.env (readable by `nisse` only) with the database URL and the
#      holdout salt filled in, and the Alpaca keys left empty;
#   7. installs the pinned Rust toolchain for `nisse` and builds the release binaries.
#
# What it does NOT do: it never asks for, reads or writes broker keys; it does not install the
# crontab; it does not open any port. Postgres keeps listening on localhost only. Those steps
# are yours and are printed at the end.
set -euo pipefail

ENGINE_USER=nisse
DB_NAME=nisse
ENV_DIR=/etc/nisse
ENV_FILE="$ENV_DIR/nisse.env"
CHECKOUT="$(cd "$(dirname "$0")/.." && pwd)"
# A machine sold as 4 GB reports a little less; swap is for machines clearly below that.
MIN_MEMORY_KB=$((3500 * 1024))
SWAP_FILE=/swapfile
SWAP_SIZE=4G

say() { printf '\nsetup: %s\n' "$*"; }
die() { printf 'setup: %s\n' "$*" >&2; exit 1; }

[[ "$(id -u)" == 0 ]] || die "run this as root (sudo $0)"
command -v apt-get >/dev/null || die "this script needs apt (Ubuntu or Debian)"
[[ "$CHECKOUT" == /opt/nisse ]] \
  || die "the checkout must be at /opt/nisse (deploy/crontab names that path); this one is $CHECKOUT"
[[ -d "$CHECKOUT/.git" ]] || die "$CHECKOUT is not a git checkout"

as_engine() { sudo -u "$ENGINE_USER" -H -- "$@"; }
as_postgres() { sudo -u postgres -H -- "$@"; }

# Sets NAME in the env file to the value on standard input, only when it is still empty. Done
# with shell builtins alone, so the value never appears in a process list.
fill_if_empty() {
  local name="$1" value line out=""
  IFS= read -r value || true
  while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ "$line" == "${name}=" ]]; then
      line="${name}=${value}"
    fi
    out+="${line}"$'\n'
  done < "$ENV_FILE"
  # Same file, same owner and mode: the redirection truncates and rewrites it in place.
  printf '%s' "$out" > "$ENV_FILE"
}

say "time zone to UTC"
timedatectl set-timezone UTC

say "packages"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq postgresql postgresql-client build-essential cmake pkg-config \
  git curl ca-certificates openssl sudo cron

systemctl enable --now postgresql >/dev/null
pg_major="$(as_postgres psql -X -At -c 'SHOW server_version_num' | cut -c1-2)"
(( pg_major >= 16 )) \
  || die "Postgres $pg_major is installed; the store needs 16 or newer (Ubuntu 24.04 and Debian 13 ship one)"

memory_kb="$(awk '/^MemTotal:/ {print $2}' /proc/meminfo)"
if (( memory_kb < MIN_MEMORY_KB )) && [[ "$(swapon --noheadings | wc -l)" == 0 ]]; then
  say "under 4 GB of memory and no swap: adding $SWAP_SIZE of swap for the build"
  fallocate -l "$SWAP_SIZE" "$SWAP_FILE"
  chmod 600 "$SWAP_FILE"
  mkswap -q "$SWAP_FILE"
  swapon "$SWAP_FILE"
  grep -q "^$SWAP_FILE " /etc/fstab || echo "$SWAP_FILE none swap sw 0 0" >> /etc/fstab
fi

say "user $ENGINE_USER"
id "$ENGINE_USER" >/dev/null 2>&1 || useradd --create-home --shell /bin/bash "$ENGINE_USER"
chown -R "$ENGINE_USER:$ENGINE_USER" "$CHECKOUT"
as_engine mkdir -p "$CHECKOUT/log" "$CHECKOUT/data"

# A build from a checkout with uncommitted changes cannot be replayed, and the engine says so in
# every decision it records. The same test as the build makes: untracked files do not count.
if [[ -n "$(as_engine git -C "$CHECKOUT" status --porcelain --untracked-files=no)" ]]; then
  die "the checkout has uncommitted changes; commit or discard them first (git -C $CHECKOUT status)"
fi

say "database $DB_NAME"
if [[ "$(as_postgres psql -X -At -c "SELECT 1 FROM pg_database WHERE datname = '$DB_NAME'")" != 1 ]]; then
  as_postgres createdb "$DB_NAME"
fi
# Migrations run as the database owner over the local socket. They create the roles
# nisse_writer and nisse_reader, which the engine's login is then made a member of.
as_postgres env DATABASE_URL="postgresql:///$DB_NAME" "$CHECKOUT/scripts/migrate.sh"

say "environment file $ENV_FILE"
install -d -m 750 -o root -g "$ENGINE_USER" "$ENV_DIR"
if [[ ! -e "$ENV_FILE" ]]; then
  install -m 600 -o "$ENGINE_USER" -g "$ENGINE_USER" "$CHECKOUT/deploy/nisse.env.example" "$ENV_FILE"
fi

# The engine's login. Its password is made here, stored only in the env file, and never
# printed. It is set only when the env file has no database URL yet, so a second run of this
# script does not lock the engine out by changing it.
if grep -q '^DATABASE_URL=$' "$ENV_FILE"; then
  db_password="$(openssl rand -hex 24)"
  # The statements go in on standard input, so the password is never in a process list. It is
  # hex, so it needs no quoting.
  as_postgres psql -X -q -v ON_ERROR_STOP=1 -d "$DB_NAME" -v role="$ENGINE_USER" <<SQL
\\set password '$db_password'
SELECT format('CREATE ROLE %I LOGIN', :'role')
 WHERE NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = :'role') \\gexec
-- An ordinary login and nothing more, whatever a role of this name was before (the dev helper
-- scripts/dev-postgres.sh makes a superuser of the same name): the store's append-only rules
-- rest on the engine not being able to bypass them.
ALTER ROLE :"role" NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
  PASSWORD :'password';
GRANT nisse_writer TO :"role";
SQL
  printf 'postgres://%s:%s@127.0.0.1:5432/%s' "$ENGINE_USER" "$db_password" "$DB_NAME" \
    | fill_if_empty DATABASE_URL
  unset db_password
fi
openssl rand -hex 32 | fill_if_empty NISSE_HOLDOUT_SALT
chown "$ENGINE_USER:$ENGINE_USER" "$ENV_FILE"
chmod 600 "$ENV_FILE"

say "Rust toolchain and release build (this takes a while the first time)"
if ! as_engine test -x "/home/$ENGINE_USER/.cargo/bin/rustup"; then
  # Downloaded to a file first, so a failed download stops here and not at the next step.
  rustup_init="$(as_engine mktemp)"
  as_engine curl --proto '=https' --tlsv1.2 -sSf -o "$rustup_init" https://sh.rustup.rs \
    || die "could not download the Rust installer from sh.rustup.rs"
  as_engine sh "$rustup_init" -y --profile minimal --default-toolchain none >/dev/null
  rm -f "$rustup_init"
fi
as_engine test -x "/home/$ENGINE_USER/.cargo/bin/cargo" || die "cargo was not installed"
# rust-toolchain.toml in the checkout pins the version; cargo installs it on first use.
as_engine sh -c "cd '$CHECKOUT' && \"\$HOME/.cargo/bin/cargo\" build --release --locked"

say "check: the engine can read the store"
if as_engine "$CHECKOUT/deploy/engine.sh" status; then
  status_ok=yes
else
  status_ok=no
fi

cat <<EOF

setup: done. Commit built: $(as_engine git -C "$CHECKOUT" rev-parse --short HEAD)
       \`deploy/engine.sh status\` worked: $status_ok

What is left is yours (docs/runbooks/paper-run.md, from step 4):

  1. Put the Alpaca PAPER keys in $ENV_FILE (APCA_API_KEY_ID, APCA_API_SECRET_KEY):
       sudo -u $ENGINE_USER -H nano $ENV_FILE
  2. Read config/limits/limits.json and confirm the limits.
  3. Rehearse stopping once: docs/runbooks/kill-switch.md.
  4. During market hours, by hand:
       sudo -u $ENGINE_USER -H $CHECKOUT/deploy/engine.sh tick
  5. When that is clean, start the schedule:
       sudo -u $ENGINE_USER -H crontab $CHECKOUT/deploy/crontab
  6. On ANOTHER machine, schedule the dead-man check (step 9 of the runbook).

Keep a copy of NISSE_HOLDOUT_SALT from $ENV_FILE somewhere safe. This script chose it; it
decides which decisions are hidden from research agents, and a rebuilt host must be given
the same value, not a new one.
EOF
[[ "$status_ok" == yes ]]
