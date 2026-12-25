"""Fail CI when documented installation pins or Cargo metadata disagree with package metadata."""
from pathlib import Path
import re
import tomllib


def main() -> None:
    root = Path(__file__).resolve().parents[1]
    version = tomllib.loads((root / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
    cargo_version = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    if cargo_version != version:
        raise ValueError(f"Cargo.toml: workspace version {cargo_version} must match pyproject.toml {version}")

    for name in ("README.md", "OPERATIONS.md"):
        text = (root / name).read_text(encoding="utf-8")
        pins = re.findall(r"@v(\d+\.\d+\.\d+)", text)
        if not pins or any(pin != version for pin in pins):
            raise ValueError(f"{name}: installation pins must match v{version}")
        if name == "README.md":
            release_tags = re.findall(r"/releases/tag/v(\d+\.\d+\.\d+)", text)
            if not release_tags or any(tag != version for tag in release_tags):
                raise ValueError(f"{name}: release tag links must match v{version}")

    example_text = (root / "opencode.example.json").read_text(encoding="utf-8")
    example_pins = re.findall(r"@v(\d+\.\d+\.\d+)", example_text)
    if any(pin != version for pin in example_pins):
        raise ValueError(f"opencode.example.json: installation pins must match v{version}")

    print(f"Installation pins and Cargo version match v{version}")


if __name__ == "__main__":
    main()
