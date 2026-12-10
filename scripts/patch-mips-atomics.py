"""Use portable 64-bit atomics in the SDK on MIPS32."""

import json
from pathlib import Path
import re
import sys
import tomllib


IMPORTS = {
    "eyeball": {
        "src/state.rs": "atomic::{AtomicU64, Ordering}",
    },
    "matrix-sdk": {
        "src/event_handler/mod.rs": "atomic::{AtomicU64, Ordering::SeqCst}",
        "src/http_client/mod.rs": "atomic::{AtomicU64, Ordering}",
        "src/http_client/native.rs": "atomic::{AtomicU64, Ordering}",
    },
    "matrix-sdk-common": {
        "src/cross_process_lock.rs": "atomic::{AtomicBool, AtomicU64, Ordering}",
        "src/linked_chunk/mod.rs": "atomic::{self, AtomicU64}",
        "src/task_monitor.rs": "atomic::{AtomicBool, AtomicU64, Ordering}",
    },
    "matrix-sdk-crypto": {
        "src/olm/group_sessions/outbound.rs": "atomic::{AtomicBool, AtomicU64, Ordering}",
    },
}

workspace = Path(sys.argv[1]).resolve()
with (workspace / "Cargo.lock").open("rb") as lockfile:
    versions = {p["name"]: p["version"] for p in tomllib.load(lockfile)["package"]}

config = ["[patch.crates-io]"]
for crate, files in IMPORTS.items():
    source = workspace / "vendor" / f"{crate}-{versions[crate]}"
    for path, old_import in files.items():
        file = source / path
        code = file.read_text()
        if code.count(old_import) != 1:
            raise SystemExit(f"Check the AtomicU64 import in {crate}/{path}")
        new_import = old_import.replace("AtomicU64, ", "").replace(", AtomicU64", "")
        new_import = re.sub(r"\{([^,{}]+)\}", r"\1", new_import)
        if new_import == "atomic::self":
            new_import = "atomic"
        code = code.replace(old_import, new_import)
        code = re.sub(r"\bAtomicU64\b", "portable_atomic::AtomicU64", code)
        file.write_text(code)
    with (source / "Cargo.toml").open("a") as manifest:
        manifest.write(f'\n[dependencies.portable-atomic]\nversion = "={versions["portable-atomic"]}"\n')
    config.append(f'{crate} = {{ path = {json.dumps(str(source))} }}')

(workspace / ".cargo").mkdir(exist_ok=True)
(workspace / ".cargo/config.toml").write_text("\n".join(config) + "\n")
