"""Writes THIRD-PARTY.txt: the licences of everything that Partyline is built from.

Run it after changing what is in Cargo.lock: python docs/third-party.py
"""

import json
import pathlib
import subprocess

root = pathlib.Path(__file__).parent.parent
command = ["cargo", "metadata", "--format-version", "1", "--locked"]
found = subprocess.run(command, cwd=root, capture_output=True, check=True).stdout
packages = [p for p in json.loads(found)["packages"] if p["source"]]
texts = {}
lines = []
for p in sorted(packages, key=lambda p: (p["name"], p["version"])):
    name = f"{p['name']} {p['version']}"
    lines.append(f"{name}: {p['license'] or 'see its own files'}, {p['repository'] or 'https://crates.io/crates/' + p['name']}")
    folder = pathlib.Path(p["manifest_path"]).parent
    for file in sorted(folder.iterdir()):
        if file.is_file() and file.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE", "COPYRIGHT")):
            text = file.read_text("utf8", "replace").replace("\r\n", "\n").strip()
            texts.setdefault(" ".join(text.split()), (text, []))[1].append(name)
line = "-" * 78
out = [
    "Partyline is built from the software below. Each part has its own licence, and\n"
    "is available in source form at the address behind it.\n",
    "\n".join(lines),
]
out += [f"{line}\n{', '.join(names)}\n{line}\n\n{text}" for text, names in texts.values()]
(root / "THIRD-PARTY.txt").write_text("\n\n".join(out) + "\n", "utf8", newline="\n")
print(len(lines), "parts,", len(texts), "texts")
