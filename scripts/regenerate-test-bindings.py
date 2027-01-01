#!/usr/bin/env python3
"""Generate and compile fixture bindings before explicitly updating their snapshots."""
import argparse
import json
import os
from pathlib import Path
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="check without updating snapshots")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[1]
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version=1"], cwd=root, text=True))
    package_id = next(p["id"] for p in metadata["packages"] if p["name"] == "protocache-test")
    subprocess.run(["cargo", "build", "-p", "protoc-gen-pcrs", "--locked"], cwd=root, check=True)
    executable = "protoc-gen-pcrs.exe" if os.name == "nt" else "protoc-gen-pcrs"
    generator = Path(metadata["target_directory"]) / "debug" / executable
    result = subprocess.check_output(
        ["cargo", "build", "-p", "protocache-test", "--locked", "--message-format=json"],
        cwd=root, env={**os.environ, "PROTOC_GEN_PCRS": str(generator)}, text=True)
    events = [json.loads(line) for line in result.splitlines()]
    out_dir = Path(next(e["out_dir"] for e in events
        if e["reason"] == "build-script-executed" and e["package_id"] == package_id))
    changed = []
    for name in ["test.pc.rs", "test.pc-ex.rs"]:
        source = (out_dir / name).read_bytes()
        dest = root / "protocache-test" / "src" / name
        if dest.read_bytes() != source:
            changed.append(name)
            if not args.check:
                dest.write_bytes(source)
    if changed:
        print(("Outdated: " if args.check else "Updated: ") + ", ".join(changed))
    else:
        print("Test bindings are current.")
    return 1 if args.check and changed else 0


if __name__ == "__main__":
    raise SystemExit(main())
