"""What scripts/gate.py runs in this repository. Plain data; the fields are explained in gate_inputs.py.

A self-test (scripts/gate.py --self-test) fails when STEPS and .gitlab-ci.yml drift apart.
"""

PROJECT = "mchub"  # passes and logs are kept in ~/.cache/gate/<PROJECT>
CI_FILE = ".gitlab-ci.yml"
CARGO_PREFIX = "scripts/lean.py"  # goes before every command that compiles, if this checkout has it

# A step comes after the ones it needs. The quick checks come first, then the ones that fail most often:
# in past rounds that was "test".
#
# Lanes: steps in one lane take turns. Every unoptimised cargo build locks target/debug, also the
# ones for wasm32 (for build scripts and macros), so side by side they would only wait for each
# other. The release bundle is built in folders of its own.
STEPS = [
    dict(name="fmt", run="cargo fmt --all -- --check", reads=["server", "web", "web tests"], tools=["rust"]),
    dict(name="size-selftest", run="python3 scripts/check_wasm_size.py --self-test", tools=["python"]),
    dict(name="bundle-selftest", run="python3 scripts/finalize_dist.py --self-test", reads=["web"],
         tools=["python", "brotli"]),
    # These four compare their own lists with the sources; the gate's also with the CI file.
    dict(name="gate-selftest", run="python3 scripts/gate.py --self-test table",
         reads=["server", "web", "web tests", "browser tests", "ci"], tools=["python"]),
    dict(name="dist-selftest", run="python3 scripts/web_dist.py --self-test", reads=["server", "web", "web tests"],
         tools=["python", "rust"]),
    dict(name="lean-selftest", run="python3 scripts/lean.py --self-test", reads=["server", "web", "web tests"],
         tools=["python"]),
    dict(name="reuse-selftest", run="python3 scripts/ci_reuse.py --self-test",
         reads=["server", "web", "web tests", "browser tests"], tools=["python"]),
    dict(name="tag-selftest", run="python3 scripts/ci/nightly_tag.py --self-test", tools=["python"]),
    dict(name="hook-selftest", run="python3 .claude/hooks/endless_wait.py --self-test", reads=["hooks"], tools=["python"]),
    # These two also read the public list of known problems, which changes without us: ask every day.
    dict(name="deny", run="cargo deny check advisories bans licenses sources", tools=["rust", "cargo-deny"], valid_days=1),
    dict(name="audit", run="cargo audit", tools=["rust", "cargo-audit"], valid_days=1, only_warns=True),
    dict(name="pot-helper", run="scripts/build_pot_helper.sh target/pot-provider", reads=["server"], tools=["node"],
         output="target/pot-provider"),
    dict(name="npm", run="npm ci --ignore-scripts --no-audit --no-fund", folder="e2e", reads=["browser tests"],
         tools=["node"], output="e2e/node_modules"),

    # These two cover the design contract (mchub-design), which reads the web app and a source of the server.
    dict(name="clippy", run="cargo clippy --locked --all-targets -- -D warnings", reads=["server", "web", "web tests"],
         tools=["rust", "cc"], lane="debug", compiles=True),
    dict(name="test", run="cargo test --locked", reads=["server", "web", "web tests"], tools=["rust", "cc", "node"],
         lane="debug", compiles=True, needs=["pot-helper"],
         env={"MCHUB_TEST_POT_HELPER_DIR": "{root}/target/pot-provider"}),
    dict(name="server", run="cargo build --locked -p mchub-server", reads=["server"], tools=["rust", "cc"],
         lane="debug", compiles=True, output="{target}/debug/mchub-server"),
    # Simpler view types halve the work. They can hide a mismatch between views, so "web" builds without them.
    # The server counts here because the design contract, one of the files it checks, names a source of it.
    dict(name="clippy-web", run="cargo clippy --locked -p mchub-web --target wasm32-unknown-unknown"
                                " --all-targets -- -D warnings", env={"RUSTFLAGS": "--cfg erase_components"},
         reads=["web", "web tests", "server"], tools=["rust", "cc"], lane="debug", compiles=True),
    dict(name="test-web", run="cargo test --locked -p mchub-web --lib", env={"RUSTFLAGS": "--cfg erase_components"},
         reads=["web"], tools=["rust", "cc"], lane="debug", compiles=True),

    dict(name="web", run="trunk build --release", locally="python3 scripts/web_dist.py", reads=["web"],
         tools=["rust", "cc", "trunk", "wasm-opt", "python", "brotli"], lane="release", compiles=True, output="dist"),
    dict(name="web-size", run="python3 scripts/check_wasm_size.py", tools=["python"], needs=["web"]),
    dict(name="browser", run="npx playwright test", folder="e2e", reads=["browser tests"], tools=["node"],
         needs=["web", "server", "npm"],
         env={"MCHUB_E2E_PORT": "{port}", "MCHUB_E2E_SERVER": "{target}/debug/mchub-server"}),
]

# Lines of the CI jobs that are no step: the gate does the same in another way.
CI_LINES_WITHOUT_STEP = [
    "test -f dist/index.html",  # a step that leaves no output has failed
    "test -f dist/index.html || trunk build --release",  # "browser" needs "web"
    "cd e2e",  # see folder
    "python3 scripts/ci/nightly_tag.py",  # only CI names a nightly
    # Only CI skips a whole job this way, by GitLab's own records.
    "status=0",
    'timeout 45 python3 scripts/ci_reuse.py "$CI_JOB_NAME" || status=$?',
    'if [ "$status" -eq 42 ]; then exit 0; fi',
]

# Which files a step reads, in a few large groups. A file in none of them counts for every step, such
# as Cargo.lock, every Cargo.toml, mchub-models, deny.toml and any new folder. A pattern that ends in /
# is a folder; * stops at the next /.
AREAS = {
    "server": ["crates/mchub-server/src/", "crates/mchub-server/assets/", "crates/mchub-server/tests/",
               "crates/mchub-server/build.rs", "crates/mchub-youtube/src/", "crates/mchub-youtube/tests/",
               "helpers/", "scripts/build_pot_helper.sh"],
    "web": ["crates/mchub-web/src/", "crates/mchub-web/js/", "crates/mchub-web/build.rs", "index.html", "styles/",
            "public/", "Trunk.toml", "scripts/finalize_dist.py", "scripts/web_dist.py"],
    "web tests": ["crates/mchub-web/tests/"],
    "browser tests": ["e2e/"],
    "ci": [".gitlab-ci.yml"],
    "hooks": [".claude/hooks/"],
    "read by no step": [
        "*.md", "*.log", "*.txt", "*.out", "*.png", "*.patch", "*.diff",  # at the top: often new and only notes
        "LICENSE", "docs/", "site/", "assets/", "deploy/", ".gitlab/", ".github/", ".claude/",
        ".gitignore", ".env.example", ".dockerignore", "docker-compose.yml", "Dockerfile*",
        "scripts/build.sh", "scripts/dev.sh", "scripts/stage_pages.sh", "scripts/vendor_player_libs.sh",
        "scripts/player-vendor/", "scripts/gen_demo_player_assets.py", "scripts/generate_pwa_icons.py",
    ],
}

# The environment variables of this project that count, as the start of a pattern: the settings that the
# server reads in CONFIG_FILE, and what its crates ask for when they are compiled.
VARIABLES = ("MCHUB_|MUSIC_|JELLYFIN_|JELLYSEERR_|SONARR_|RADARR_|TUBE_|SPONSORBLOCK_|DEARROW_|GITHUB_TOKEN|"
             "LEPTOS_|SERVER_FN_|DISABLE_SERVER_FN_|LIBSQLITE3_|SQLITE_|RING_|ICU4X_")
CONFIG_FILE = "crates/mchub-server/src/config.rs"

# The versions that count for the steps that use a tool; a step whose tool is missing cannot run. Trunk
# picks wasm-bindgen from Cargo.lock, and wasm-opt by its own version unless one is installed. The lock
# file in e2e/ pins Playwright, and Playwright pins the browser.
TOOLS = {
    "rust": "rustc -vV",
    "cc": "cc --version",
    "trunk": "trunk --version",
    "wasm-opt": "sh -c 'wasm-opt --version 2>/dev/null || echo from trunk'",
    "node": "node --version",
    "python": "python3 --version",
    "cargo-deny": "cargo deny --version",
    "cargo-audit": "cargo audit --version",
    # As in finalize_dist.py: Python's module if there is one, else the program.
    "brotli": """sh -c 'python3 -c "import brotli; print(brotli)" 2>/dev/null || brotli --version'""",
}
