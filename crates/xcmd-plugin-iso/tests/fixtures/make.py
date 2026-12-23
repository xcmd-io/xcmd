"""Writes the ISO test images (gzipped): python3 make.py, with pycdlib
(pip install pycdlib). The tests decompress them.

* rr-joliet.iso.gz: ISO 9660 with Rock Ridge 1.09 and Joliet.
* plain.iso.gz: ISO 9660 level 1 only (8.3 names with versions).
* udf.iso.gz: UDF 2.60 bridge, with a stub ISO 9660 README as Windows
  install images have.
"""

import gzip
import io

import pycdlib

BIG = bytes((i * 7) % 251 for i in range(300_000))
MTIME = 1_700_000_000


def gz(name, iso):
    out = io.BytesIO()
    iso.write_fp(out)
    iso.close()
    with gzip.GzipFile(name, "wb", mtime=0) as f:
        f.write(out.getvalue())


def add(iso, data, iso_path, **names):
    iso.add_fp(io.BytesIO(data), len(data), iso_path, **names)


def rr_joliet():
    iso = pycdlib.PyCdlib()
    iso.new(interchange_level=3, rock_ridge="1.09", joliet=3, vol_ident="RRJOLIET")
    iso.add_directory("/DOCS", rr_name="docs", joliet_path="/docs")
    add(iso, b"hello\n", "/README.TXT;1", rr_name="readme.txt", joliet_path="/readme.txt")
    add(iso, b"# Guide\n", "/DOCS/GUIDE.MD;1", rr_name="A guide with a long name.md", joliet_path="/docs/A guide with a long name.md")
    add(iso, BIG, "/BIG.BIN;1", rr_name="big.bin", joliet_path="/big.bin")
    iso.add_symlink("/LINK.;1", rr_symlink_name="link", rr_path="readme.txt", joliet_path="/link")
    iso.add_directory("/DOCS/DEEP", rr_name="deep", joliet_path="/docs/deep")
    add(iso, b"deep", "/DOCS/DEEP/FILE.TXT;1", rr_name="file.txt", joliet_path="/docs/deep/file.txt")
    gz("rr-joliet.iso.gz", iso)


def plain():
    iso = pycdlib.PyCdlib()
    iso.new(vol_ident="PLAIN")
    iso.add_directory("/SUB")
    add(iso, b"plain", "/FILE.TXT;1")
    add(iso, b"sub", "/SUB/NOEXT.;1")
    gz("plain.iso.gz", iso)


def udf():
    iso = pycdlib.PyCdlib()
    iso.new(udf="2.60", vol_ident="UDFDISC")
    add(iso, b"This disc contains a UDF file system.\n", "/README.TXT;1")
    iso.add_directory(udf_path="/sources")
    add(iso, b"udf readme", "/U1.;1", udf_path="/Read Me.txt")
    add(iso, BIG, "/U2.;1", udf_path="/sources/install.bin")
    gz("udf.iso.gz", iso)


rr_joliet()
plain()
udf()
