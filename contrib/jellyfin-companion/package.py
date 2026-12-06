"""Package the tested companion DLL for Jellyfin's catalog installer."""
import argparse
import hashlib
from pathlib import Path
import xml.etree.ElementTree as ET
import zipfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dll", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()

    root = Path(__file__).resolve().parent
    dll_name = "Jellyfin.Plugin.RyokanCompanion.dll"
    if args.dll.name != dll_name:
        parser.error(f"Expected {dll_name}")

    version = ET.parse(root / "Jellyfin.Plugin.RyokanCompanion.csproj").findtext("./PropertyGroup/Version")
    args.output.mkdir(parents=True, exist_ok=True)
    archive = args.output / f"Jellyfin.Plugin.RyokanCompanion-v{version}.zip"
    files = [(dll_name, args.dll), ("LICENSE", root.parents[1] / "LICENSE")]
    with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_STORED) as package:
        for name, path in files:
            entry = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
            entry.create_system = 3
            entry.external_attr = 0o100644 << 16
            package.writestr(entry, path.read_bytes())

    payload = archive.read_bytes()
    digest = hashlib.sha256(payload).hexdigest()
    archive.with_suffix(".zip.sha256").write_text(f"{digest}  {archive.name}\n", encoding="utf-8")
    print(f"{archive.name}\nJellyfin checksum {hashlib.md5(payload, usedforsecurity=False).hexdigest()}\nSHA-256 {digest}")


if __name__ == "__main__":
    main()
