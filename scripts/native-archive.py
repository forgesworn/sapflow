#!/usr/bin/env python3
"""Write a repeatable ZIP or AAR from an existing native package directory."""

import argparse
from pathlib import Path
import plistlib
import shutil
import stat
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo


def order_slices(root):
    # Xcode emits these records in arbitrary order. Sort the generated
    # metadata before SwiftPM tests the package, leaving the libraries alone.
    path = root / "Info.plist"
    if path.is_symlink() or not path.is_file():
        raise ValueError("Expected a regular XCFramework property list")
    metadata = plistlib.loads(path.read_bytes())
    libraries = metadata["AvailableLibraries"]
    if not libraries or len({lib["LibraryIdentifier"] for lib in libraries}) != len(libraries):
        raise ValueError("Missing or duplicate XCFramework slice")
    libraries.sort(key=lambda lib: lib["LibraryIdentifier"])
    path.write_bytes(plistlib.dumps(metadata))


def add(archive, path, base):
    mode = path.lstat().st_mode
    name = path.relative_to(base).as_posix()
    if stat.S_ISDIR(mode):
        entry = ZipInfo(name + "/")
        entry.create_system = 3
        entry.external_attr = ((stat.S_IFDIR | 0o755) << 16) | 0x10
        archive.writestr(entry, b"")
        for child in sorted(path.iterdir()):
            add(archive, child, base)
    elif stat.S_ISREG(mode):
        # ZipInfo defaults to the ZIP epoch. Do not copy host timestamps,
        # user/group IDs, resource forks or the build user's umask.
        entry = ZipInfo(name)
        entry.create_system = 3
        entry.compress_type = ZIP_DEFLATED
        permissions = 0o755 if path.suffix == ".so" else 0o644
        entry.external_attr = (stat.S_IFREG | permissions) << 16
        with path.open("rb") as source, archive.open(entry, "w") as target:
            shutil.copyfileobj(source, target, length=1024 * 1024)
    else:
        raise ValueError("Unexpected symlink or special file in native package")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kind", choices=("aar", "sdk", "xcframework"))
    parser.add_argument("source", type=Path)
    parser.add_argument("output", type=Path, nargs="?")
    args = parser.parse_args()
    root = args.source
    if root.is_symlink() or not root.is_dir():
        parser.error("Expected a native package directory")
    if args.kind == "xcframework":
        if args.output or root.suffix != ".xcframework":
            parser.error("Expected only the generated XCFramework directory")
        order_slices(root)
        return
    if not args.output or root.resolve() in args.output.resolve().parents:
        parser.error("Expected a separate output file")
    with ZipFile(args.output, "x") as archive:
        if args.kind == "aar":
            for child in sorted(root.iterdir()):
                add(archive, child, root)
        else:
            add(archive, root, root.parent)


if __name__ == "__main__":
    main()
