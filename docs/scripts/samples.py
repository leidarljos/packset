#!/usr/bin/env python3
"""Console samples for the README and the guides, from the built commands.

A page asks for a sample by name in a cog marker, and cog writes the answer
under it. ``cog --check`` then fails when a command prints something else
than its page shows.

Each guide types into a pack of its own, in a scratch home on a free port.
Two things differ from one run to the next, the clock and the writer's
process id, and a claim's id is made of both. A small preloaded library
answers them for the sample processes: the time from a file the session
writes, the process id with a constant.
"""

from __future__ import annotations

import datetime as dt
import functools
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))

# The first command of every guide runs at this instant.
START = dt.datetime(2026, 9, 12, 8, 54, 37, 394_000, tzinfo=dt.timezone.utc)

# What a page may call besides the packset binaries. The samples see no
# other program, so an encoder installed on the host stays out of them.
TOOLS = ("bash", "cat", "curl", "jq")

SHOWN = "127.0.0.1:8761"
CLAIM_ID = re.compile(r"\b[0-9a-f]{32}\b")

# ``--version`` ends with the commit the build came from. The pages show this
# example in its place, whatever commit the tree is at.
COMMIT = re.compile(r"\((?:[0-9a-f]{8}\+?|unknown)\)")
SHOWN_COMMIT = "(1a2b3c4d)"

FIXED_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

/* SAMPLE_CLOCK names a file with the time in milliseconds. A
   missing or empty file ends the process: a sample written at the wall
   clock would not repeat. */
int clock_gettime(clockid_t id, struct timespec *out) {
    if (id != CLOCK_REALTIME && id != CLOCK_REALTIME_COARSE) {
        int (*next)(clockid_t, struct timespec *) = dlsym(RTLD_NEXT, "clock_gettime");
        return next(id, out);
    }
    const char *path = getenv("SAMPLE_CLOCK");
    char text[32] = "";
    int file = path ? open(path, O_RDONLY | O_CLOEXEC) : -1;
    if (file < 0 || read(file, text, sizeof text - 1) <= 0) {
        _exit(70);
    }
    close(file);
    long long ms = atoll(text);
    out->tv_sec = ms / 1000;
    out->tv_nsec = ms % 1000 * 1000000;
    return 0;
}

pid_t getpid(void) { return 4242; }
"""


@functools.cache
def build() -> Path:
    """Build the commands and the preloaded library; return the library."""
    subprocess.run(["cargo", "build", "--quiet", "-p", "packset"], cwd=ROOT, check=True)
    source = TARGET / "samples-fixed.c"
    source.write_text(FIXED_C)
    library = source.with_suffix(".so")
    subprocess.run(
        ["cc", "-shared", "-fPIC", "-o", str(library), str(source), "-ldl"], check=True
    )
    return library


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class Session:
    """A reader's shell in a scratch home, and the writer its commands start."""

    def __enter__(self) -> Session:
        library = build()
        # Beside the build, so the commands are hard links and the encoder
        # a workspace build leaves next to them is not in reach.
        self._scratch = tempfile.TemporaryDirectory(prefix="samples-", dir=TARGET)
        self.home = Path(self._scratch.name)
        binaries = self.home / "bin"
        binaries.mkdir()
        for name in ("packset", "packsetd"):
            os.link(TARGET / "debug" / name, binaries / name)
        for name in TOOLS:
            if (found := shutil.which(name)) is None:
                raise SystemExit(f"the samples need {name}")
            (binaries / name).symlink_to(found)
        self.address = f"127.0.0.1:{free_port()}"
        self.clock = self.home / "clock"
        self.now = START
        self.ids: list[str] = []
        self.env = {
            "HOME": str(self.home),
            "PATH": str(binaries),
            "LC_ALL": "C.UTF-8",
            "TZ": "UTC",
            "PACKSET_PORT": self.address.rpartition(":")[2],
            "SAMPLE_CLOCK": str(self.clock),
            "LD_PRELOAD": str(library),
        }
        return self

    def __exit__(self, *_: object) -> None:
        # The port and the home are this session's, so this is its writer.
        self.env.pop("PACKSET_URL", None)
        self._bash("packset stop")
        self._scratch.cleanup()

    def _bash(self, command: str) -> subprocess.CompletedProcess[str]:
        following = self.clock.with_suffix(".next")
        following.write_text(str(round(self.now.timestamp() * 1000)))
        following.replace(self.clock)
        return subprocess.run(
            ["bash", "-c", command],
            cwd=self.home,
            env=self.env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=60,
        )

    def wait(self, **delay: int) -> None:
        """Let time pass between two commands."""
        self.now += dt.timedelta(**delay)

    def stamp(self) -> str:
        return self.now.strftime("%Y-%m-%dT%H:%M:%SZ")

    def type(self, *commands: str) -> str:
        """Run each command a second after the one before it."""
        return "".join(map(self._one, commands))

    def _one(self, shown: str) -> str:
        self.wait(seconds=1)
        command = shown.replace(SHOWN, self.address)
        if assignment := re.fullmatch(r"export (\w+)=(\S+)", command):
            self.env[assignment[1]] = assignment[2]
            return f"$ {shown}\n"
        done = self._bash(command)
        said = done.stdout.replace(self.address, SHOWN).replace(str(self.home), "~")
        said = COMMIT.sub(SHOWN_COMMIT, said)
        if done.returncode != 0:
            raise SystemExit(f"{shown!r} exited {done.returncode}:\n{said}")
        self.ids += [i for i in CLAIM_ID.findall(said) if i not in self.ids]
        return f"$ {shown}\n{said}"


LEXICAL = "The lexical default is BM25+. It scored 0.635 hit@1 against 0.615 for BM25."
FUSING = "CombMNZ over RRF for fusing two ballots."
TRUST = "Trust rows live in the pack as trust atoms. The settle reads them."
MORE = (
    "A settle under learned trust weighs each vote by its trust row.",
    "The Org exporter fails on a source block with no language.",
    "Sphinx warns on each grid table the Org exporter wraps.",
)
BEARER = 'curl -s -H "Authorization: Bearer $(cat ~/.local/share/packset/token)"'


def install() -> dict[str, str]:
    with Session() as s:
        return {"install": s.type("packset --version")}


def first_minute() -> dict[str, str]:
    with Session() as s:
        return {
            "first-minute": s.type(
                "packset ensure",
                f'packset remember --workspace demo "{LEXICAL}"',
                f'packset prefer --workspace demo "{FUSING}"',
                "packset search --workspace demo ballots BM25",
                "packset due demo",
                "packset island --workspace demo which lexical scorer",
            )
        }


def tutorial() -> dict[str, str]:
    with Session() as s:
        made = {
            "tutorial-start": s.type(
                "packset ensure",
                "export PACKSET_URL=http://127.0.0.1:8761",
                "packset status demo | jq '{workspace, live}'",
            ),
            "tutorial-remember": s.type(
                f'packset remember --workspace demo "{LEXICAL}"',
                f'packset prefer --workspace demo "{FUSING}"',
                "packset status demo | jq '{home, live, live_by_kind}'",
            ),
            "tutorial-search": s.type(
                "packset search --workspace demo ballots BM25",
                "packset search --workspace demo rainfall",
            ),
            "tutorial-review": s.type(
                "packset due demo",
                f"packset grade {s.ids[0]} demo",
            ),
        }
        s.wait(days=1)
        made["tutorial-tomorrow"] = s.type("packset due demo")
        made["tutorial-export"] = s.type(
            "packset export --into bag/data/atoms demo",
            "jq -r .text bag/data/atoms/demo.jsonl",
        )
        return made


def howto() -> dict[str, str]:
    """One pack from the top of the page to its end."""
    with Session() as s:
        s.type("packset ensure")
        made = {
            "howto-name": s.type(
                "export PACKSET_WORKSPACE=seat",
                f'packset remember "{TRUST}"',
                "packset status | jq '{workspace, live}'",
            ),
            "howto-pin": s.type("packset pin review", "packset pin", 'packset pin ""'),
        }
        trust = s.ids[-1]
        before = s.type('packset remember "The default fuse is RRF."')
        s.wait(days=1)
        after = s.type('packset remember "The default fuse is CombMNZ."')
        s.wait(hours=-12)
        noon = s.stamp()
        s.wait(hours=12)
        made["howto-as-of"] = before + after + s.type(
            "packset search default fuse",
            f"packset search --as-of {noon} default fuse",
        )
        mistake = s.type('packset remember "Late interaction is on by default."')
        made["howto-retract"] = mistake + s.type(
            f"packset retract {s.ids[-1]} --why deed-file-encoder-run",
            "packset search late interaction",
        )
        made["howto-cite"] = s.type(
            f"export PACKSET_URL=http://{SHOWN}",
            f"{BEARER} $PACKSET_URL/v1/atoms -d '"
            '{"workspace":"seat","kind":"lesson","text":"CombMNZ won the fuse table.",'
            '"entities":["deed-file-fuse-table"]}\' | jq -r .id',
            "packset accessions",
            "packset citers deed-file-fuse-table",
        )
        made["howto-panel"] = s.type("packset status | jq .panel")
        made["howto-islands"] = s.type(
            *(f'packset remember "{claim}"' for claim in MORE),
            "packset islands",
            "packset island settle a vote with learned trust",
        )
        made["howto-fire"] = s.type(
            "packset island --fire settle a vote with learned trust",
            f"packset fire {trust} {s.ids[-3]}",
        )
        made["howto-encoder"] = s.type("packset status | jq .embedder")
        over_http = f'{BEARER} "$PACKSET_URL/v1/search?workspace=seat&q=fuse&'
        made["howto-relevance"] = s.type(
            "packset search --rank relevance default fuse",
            f"{over_http}rank=relevance\" | jq .rank",
        )
        made["howto-rerank"] = s.type(
            "packset search --rerank default fuse",
            f"{over_http}rerank=1\" | jq .rerank",
        )
        made["howto-export"] = s.type("packset export --into bag/data/atoms seat")
        return made


@functools.cache
def samples() -> dict[str, str]:
    """Every sample, run twice and kept only when both runs agree."""
    first, second = (
        install() | first_minute() | tutorial() | howto() for _ in range(2)
    )
    if moved := [name for name in first if first[name] != second[name]]:
        raise SystemExit(f"these samples change between runs: {', '.join(moved)}")
    return first


def org(name: str) -> str:
    return f"#+begin_src console\n{samples()[name]}#+end_src\n"


def markdown(name: str) -> str:
    return f"```console\n{samples()[name]}```\n"


if __name__ == "__main__":
    wanted = sys.argv[1:] or samples()
    print("\n".join(f"== {name}\n{samples()[name]}" for name in wanted))
