"""检查 APK 内 ELF 加载段对齐，补充 zipalign 仅针对压缩包内文件偏移的检查。"""
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
from zipfile import ZipFile


def check_apk(apk, readelf):
  """检查包中每个 64 位原生库，拒绝缺失或不能在 16 KiB 内存页上加载的产物。"""
  with ZipFile(apk) as package, TemporaryDirectory() as tmp:
    libraries = [p for p in package.namelist()
                 if p.startswith(("lib/arm64-v8a/", "lib/x86_64/")) and p.endswith(".so")]
    if not libraries:
      raise SystemExit("APK contains no 64-bit native libraries")
    for path in libraries:
      binary = Path(tmp) / "library.so"
      binary.write_bytes(package.read(path))
      headers = subprocess.check_output([readelf, "-lW", binary], text=True)
      alignments = [int(line.split()[-1], 0) for line in headers.splitlines()
                    if line.lstrip().startswith("LOAD ")]
      print(f"{path} LOAD alignments: {alignments}")
      if not alignments or min(alignments) < 16384:
        raise SystemExit(f"{path} does not support 16 KiB pages")


if __name__ == "__main__":
  check_apk(*sys.argv[1:])
