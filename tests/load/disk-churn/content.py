"""The bytes of every file the churn origin serves, made on the fly so the origin needs no disk.

A file is named `<stem>-<MiB>[-c].bin`; it is that many MiB, each MiB a 64-byte header unique to
the file and the MiB (so no two files share a digest) followed by the same random filler. The
driver checks what it receives against the same function, MiB by MiB, without hashing.
"""

import hashlib
import random

MIB = 1 << 20
FILLER = random.Random(0).randbytes(MIB)


def size_of(name):
    """The size in bytes of the file `name`, and whether it is sent chunked (no length)."""
    parts = name[: -len(".bin")].split("-")
    chunked = parts[-1] == "c"
    if chunked:
        parts = parts[:-1]
    return int(parts[-1]) * MIB, chunked


def block(name, i):
    """The `i`th MiB of the file `name`."""
    head = hashlib.sha256(("%s:%d" % (name, i)).encode()).digest() * 2
    return head + FILLER[64:]
