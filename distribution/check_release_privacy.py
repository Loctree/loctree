#!/usr/bin/env python3
"""Refuse Loctree release archives that contain private text or build paths.

Usage:
  check_release_privacy.py ARCHIVE...
  check_release_privacy.py --version X.Y.Z DIRECTORY

The second form requires the complete set of release archives and is the check
to run on the final signed files. Archives are read in memory: nothing is
extracted or executed. A refusal names the member, the rule and the length of
the text run, never the matched text, because build logs can be public.
"""

import argparse
import functools
import hashlib
import re
import sys
import tarfile
import unicodedata
from pathlib import Path
from urllib.parse import unquote

LOCTREE = {"loct", "loctree", "loctree-mcp", "loctree-lsp"}
AICX = {"aicx", "aicx-mcp"}
TARGETS = {
    "aarch64-apple-darwin": LOCTREE | AICX,
    "x86_64-apple-darwin": LOCTREE,
    "x86_64-unknown-linux-gnu": LOCTREE | AICX,
    "x86_64-unknown-linux-musl-core": LOCTREE,
    "x86_64-pc-windows-msvc": LOCTREE | AICX,
}
# The private daily build ships this one archive. It is not part of a release.
PRIVATE_TARGETS = {"aarch64-apple-darwin-core": LOCTREE}

# SHA-256 of case-folded names and repository slugs. The digests keep the words
# out of this file; they are identifiers, not a way to protect a secret.
NAMES = {
    "527bc96e01d06a60a1157700059ea2d66906584a2f760f87c6e371a4bf5dc252",
    "5732b132b7128581224291429b23dea1bb2bfb431395a12c61cf495f018a328f",
    "97b7c71dc6b0d55cac3b0b51485774d6c85cac567e4cc1ec5db33bde25728342",
    "94faf4cd718fc709618ab2dcdd95ef087a2cc981cbc1f9a620351af1faf4f4fc",
    "6eeeecf3a0b3e1525022df94bef3ca74851b5121d1d266e34c1386df221342a7",
    "ce477072b3ae31a10ece2f6b0849d22343f7762a2598e7a943adfdff986c28ae",
    "39c967ef901a2934ebc93ccedb62843768529dbd2e1646996948926f6a589f62",
    "b0e28b52361ccc296795cdb6956329d2570dda297e556c0a1ad9bd8daf30530e",
    "cc5c6d230c11e80cb2281122a203bb17f0dd8f0e16b1a9c78ea5dccea065c6a1",
    "d6e7ce67b180d6046751049b03ebc6f27964394021ce91a5e34305efff293d1c",
    "aff1fcab0db0d2785d84bb0c585a5ab377419fbd29d4bf9af856e460c9ccc886",
    "ccbee7b860e9ea5bb9544d453e36c3186a1a6de6d9088fe785d1c0a9521ee646",
    "ea830172bc27080fb669b2d6afe79b9640f37b5abc1c0d6111e3b469d7d37e0c",
    "effc91fdc7a327c7c0c829242c4198b8eabd2f2ea717cda94864c2234bbc33d0",
    "07af5ceac316a2e12ef3aa07e894fbbf46aad76da7347a95db558ba281597cdf",
    "01a255c416a75ec17053b523a7fb0488d9b6de83d9af548c80328879ffad52a5",
    "2966e0537d35c2d6fb59231a7ef1c74bad21846c68eb318ff7fe0d31f1cbd79f",
    "ad6cb01d360e5b598e205bc5a3957910b4569b3c806e555447922b3c22338ef2",
    "28fd7eaee1781a927392e7d4f4452e3d817458e26b241b22c7dd4b72d53910a9",
    "487025f2dc0f0a8bd20ff40c309cdf09268359e62b125d2f4b06dc250c2870b8",
    "2da5cd8d9951fe48949e9dd61e64115ed3cbdcf4c4b62a64cabfae100049c1e2",
    "baf0f4a3807d19f6c7552582fb14e34e66929af7e2b7eb9a9c5267edd7cbc537",
    "71c3c19a0452f77bc2cc961ae1f494d7a3545384db934f7b79608420b8a28547",
    "50bd8b3ee477858f05f1309c7491cc5593bdb1cb8123e09f99d278ed62bd9a4a",
    "9fe4669f06595c22ae4951fea0e795fc7d8fad8d6272ba709c284e9c66245a7e",
    "5743b09c3effde11a07b5629f4b326cfc999baf76212a809d4bf614de245283b",
    "ffdd080824484d50506b407ca0a01c373a36f390e0621c2b715ae55dce73c6ce",
    "5b09f7003e23d36b1cce61d229d515be9faa6847ff93b3f53b46b6876f096b8a",
    "5bef68aced474a928545c406b25252d62f7708ad7f52c73ece2d6e8d6360d591",
    "2096f2aaecd7cf952c31d894a6fc7e724ebae62ff440ade5534c2c41c4ce24e7",
}
# SHA-256 of three consecutive normalized words from queries that must not ship.
PHRASES = {
    "0fee196c45e428a890fd18dce27f2c8e6ccd74e1ccddcd591d5a85712422402b",
    "12f7e8b9b6e6ad85b3719ff782a4d249646304b4bb39870a2ee93babe563eda9",
    "1ff23d78966c39f39d823a0446126c0b7fb67b6080aea0ef286a7ad83c41b213",
    "20dc0994c41003d411993f5a147a1de73e488d3d4bd04cc52c765f5611d04451",
    "2390c91165e7b20aaa5ca194a20bace6c067752e424eb4fa7d68fefac8f9681f",
    "2521179a3bc9194931e1060712f113c528de83b8c4135c3e2521f8fd0b31a156",
    "41e6d5b4647267659b837ad83071215ec03acea62024bd24eccf9514edf167c0",
    "45319f3b9f401efe0d56e94f09ae6246d4bc0948b81bc25f226296e77294e1fc",
    "e701095b613fd9b13831b2d89256781c30853519dba453b4d7a0a19cca7e909b",
    "47f987c0684fd27cc926a407c3296e32e17a07d634a70d22f3ccba2a3ea54822",
    "4edad253aaceee0c3ba38b29a1c1433678948f913564c5cd8eda9f410049120b",
    "58e9518684fc24a0e6f58a0f46e8b9c7ef8fb4fa8fcc4ab967c28654ab3f06b0",
    "5941bd8f5ea11c92e52bb6b62c725e633658be8473960d3a88e3089075170716",
    "5ef09fd69c86770b96d3bc4096761c7eea46a3d7f74049cf01960948cd30e5cd",
    "5f47018c919d7935553bb2b7ceda7f8febcb061c2cfd7133fc67067597738246",
    "608b1ac7ddf9a297e104585d61cf0969a562e7ae126f0397fed371cf8ea30433",
    "70266e562aa8e58e0b1dbe524daf86d98c2d7f8a4adc63e2f3d0fbdb80a0fbe8",
    "7242525998c45ae9280036d7bfcf456fca2ecc428aa7f9a6ef5d8896c82399c4",
    "7624e0ed850253727c2e0bf4435d733ef75d55765f2cdfe9aba11a3d4f416c23",
    "778c2ca5b6e8043206203e5dd7ef66f39c5fe2729a4c9e50711ae936f28ee29d",
    "7fe57fbbd71c91b1a7729c510dd6e76885b80c8d74a83033045090df8d52ca6d",
    "87beb0b540d4f0b826471faa227a6381f5d9271acbf03db279290c6711d84886",
    "9a6ab59c5ff8f763e202dd070b921b473064336e342ee31746fe65798e23e948",
    "af3e08cb42b684326e5bb9b15489baa5a174e0163418e5a12be369465cf85382",
    "b114397426f6439cb473817ff0b927e66162c75d54d3f95651e6a5616d55a773",
    "b5829f8b0c0d9b81ee2cbce8e1f9c1558ed2a7ada84b976672c0f981799b43c6",
    "ba7022dec99c5558747477236e4cbd6504a89195dee24c91b62d05864ef878ab",
    "bb5285f03049c5cc356772d04f9b503fb260d57fbcc6143761694be08326c3c1",
    "be19fa5a9760167cc83a3ded65f620d9cbf6e00164fa98c73015c469c86a63e7",
    "cd58a3eacd89018d524f6ad59f4e56a8f6042e21553fc83f9be54659b8f824c3",
    "d30a2c416f8970bbac7931f6f73556491766828ba2d0c1849c6ffcbd6f77ccf0",
    "d39f229b88b292f79480e00261f86aae0c135522faa0cdaa2d9e6f57aa8bcb14",
    "d4343cd0e1a0df01acdbe31ae947e079ad44ba365db467d37e2a5f839c5ff444",
    "d6dc95b102965c832e48a339b4c124069f103c3a35b335fc7a3e93bfbbb5226c",
    "da0d0746bb1bc28808e0d8d95c7072d8d90ba4d892c2da2491561353eaa0d73b",
    "dcfca968f0f01058d97e406106214ceddb62d199f45531824d8856ef77bd6c02",
    "dd869983fdc0d0726e5064058589183d6104f132e3e43ac69192653b5c0b7f8e",
    "e16eac005630e2b0cb1439f9652ed4a304c353ace216088e6c6ecf251656cd2c",
    "f6cb94c48b8e14aeaa02a04d45820b78f6933469ac1acc2c2bff38710abc14d5",
    "fba9f46d730fedd2781a9958c2a83fd897af04eb6b19d76bdf740c74c6ed63d6",
    "4e85c6f56dde69c5c78246fb1a670807bc86b5ddeae91a2730c727074ac57c37",
    "3efbad6fe9e33fdd4ef1cd77b7ea5dc3a64e1aede3a36d9d7d5e1dc9d4d16c62",
    "70f16a441adc95de3753739ac0ad3eceebd78dcd0163b6431d1c4a49009047dd",
    "37a7f8df906911ff13cfb6d5cee851af6484c2d8ce1486e4a780970297b0a1d1",
    "450db31922d0dd2f514fb3736fef7f52faa17d32df84b939e6eadd94c6209e47",
    "48e4da199eaf8f61869d0235c23609f010979f83aeac6ccfc1371ad7c898bb72",
    "ee6c2f0ae8219c966c8a98fcdc19face4a836e8ca9fe23910c4c99fdbbecf5c0",
    "91d434852ca6a252a06fdbd9fdcfbca898d21dda2927e861348d1e733642891d",
    "495e5aacc4f2ccc029a3608fb93b58d1084b78db105815a187bf456d664e84cc",
    "4f7aadaaf0863f5b3df2e66333bd6be6f4b8af5d2e58d6892da278267483382e",
    "2f865281f8bca151442cfb8aa0d4eca29d07a68937272cf302c57928f122fa05",
}
# Certificate common name and organization inside a Developer ID signature.
APPLE_SUBJECTS = {
    "de9e90328bae2a8358997d22f757be95aae55715d56e22f28e7ef2bf50100f66",
    "0afcc0429b5aaebbb3bc05d4f485922691fb67d065b914cd0446bf5af2662b8d",
}

# `[^` starts a character class in the redaction patterns that the tools contain.
HOME = re.compile(r"/(?:users|home)/(?!\[\^)([^/ \t\r\n\"'<>:?#!`,;)]+)")
HOST = re.compile(
    r"(?<![\d.])(?:10\.\d{1,3}|192\.168|172\.(?:1[6-9]|2\d|3[01])"
    r"|100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7]))\.\d{1,3}\.\d{1,3}(?![\d.])"
    r"|\b[\w-]+\.(?:ts\.net|local|lan|internal|home\.arpa)\b"
    r"|\bf[cd][0-9a-f]{2}:[0-9a-f:]*:"
)
RUN_ID = re.compile(r"\b[a-z]{2,12}-\d{6}-(\d{6})-(\d{5})\b")
UUID = re.compile(
    r"\b[a-f0-9]{8}-([a-f0-9]{4})-[47][a-f0-9]{3}-[89ab][a-f0-9]{3}-([a-f0-9]{12})\b"
)
WORK_LABEL = re.compile(
    r"\b(?:cut|lane|band|sprint) \d+\b|\bthr[o]ne\b"
    r"|\bembarg[o]\b|\b(?:operator|f[o]under) decision\b"
)
# Four characters are enough for this label, so machine code and signatures can
# contain it by chance. In binary data it counts only inside a longer text run.
SHORT_LABEL = re.compile(r"\bw\d+-[tr]?\d+\b")
SHORT_LABEL_MIN_RUN = 12
WORDS = re.compile(r"[^\W_]+(?:-[^\W_]+)*")
ASCII_TEXT = re.compile(rb"[\t -~]{4,}")
UTF16_TEXT = re.compile(rb"(?:[ -~]\x00){4,}")
UNICODE_TEXT = re.compile(r"[^\x00-\x1f\ufffd]{4,}")

# Linkers store unrelated string literals side by side, so only the exact public
# literal is removed. The rest of the line is still checked.
PUBLIC_LITERALS = (
    # Rust standard library source and panic text.
    "/library/core/src/num/flt2dec/strategy/dragon.rs",
    "internal error: ",
    # Install directories and environment file names that the tools read.
    ".cargo/bin.local/bin",
    ".stage.local",
    ".local/share",
    ".local/bin",
)
# Parser version identifiers stored in existing AICX records.
AICX_LITERALS = ("gemini-adapter-v2-thr\x6fne", "thr\x6fne-w2-t9-2026-08-27")


class PrivacyError(ValueError):
    pass


@functools.lru_cache(maxsize=1 << 18)
def digest(value):
    return hashlib.sha256(value.encode(errors="replace")).hexdigest()


def normalize(line):
    value = unicodedata.normalize("NFKC", unquote(line)).casefold()
    return re.sub(r"[/\\]+", "/", value)


def private_name(words):
    for word in words:
        parts = word.split("-")
        for start in range(len(parts)):
            for size in range(1, min(3, len(parts) - start) + 1):
                if digest("-".join(parts[start : start + size])) in NAMES:
                    return True
    return False


def reason(line, short_labels=True):
    """Return the rule that one line breaks, or None."""
    value = normalize(line)
    if any(match[1] != "user" for match in HOME.finditer(value)):
        return "home directory"
    if "/volumes/" in value:
        return "build volume"
    if any(match[0] != "100.64.0.1" for match in HOST.finditer(value)):
        return "private host"
    if WORK_LABEL.search(value):
        return "internal work label"
    if short_labels and SHORT_LABEL.search(value):
        return "internal work label, short form"
    if RUN_ID.search(value):
        return "internal work label, run identifier"
    # Synthetic UUIDs use a zero second group or a low-entropy tail.
    if any(m[1] != "0000" and len(set(m[2])) > 6 for m in UUID.finditer(value)):
        return "session identifier"
    words = WORDS.findall(value)
    if any(digest(" ".join(t)) in PHRASES for t in zip(words, words[1:], words[2:])):
        return "private query"
    if private_name(words):
        return "private name"
    return None


def lines(data):
    if b"\0" not in data:
        yield from data.decode("utf-8", errors="replace").splitlines()
        return
    for match in ASCII_TEXT.finditer(data):
        yield match[0].decode("ascii")
    for match in UTF16_TEXT.finditer(data):
        yield match[0].decode("utf-16le")
    for match in UNICODE_TEXT.finditer(data.decode("utf-8", errors="replace")):
        if not match[0].isascii():
            yield match[0]


def check_member(name, data, seen):
    program = Path(name).name.removesuffix(".exe")
    literals = PUBLIC_LITERALS + (AICX_LITERALS if program in AICX else ())
    signed = program in LOCTREE | AICX and data.startswith(b"\xcf\xfa\xed\xfe")
    binary = b"\0" in data
    found = reason(name)
    if found:
        raise PrivacyError(f"{found} (member name)")
    for line in lines(data):
        size = len(line)
        short_labels = not binary or size >= SHORT_LABEL_MIN_RUN
        if signed and digest(line) in APPLE_SUBJECTS:
            continue
        for literal in literals:
            line = line.replace(literal, " ")
        # The suite binaries share most of their text. A run accepted without the
        # short label rule must not hide the same text in another member.
        if (line, short_labels) in seen:
            continue
        found = reason(line, short_labels)
        if found:
            raise PrivacyError(f"{found} (text run of {size} characters)")
        seen.add((line, short_labels))


def check_archive(path, seen):
    targets = TARGETS | PRIVATE_TARGETS
    target = next((t for t in targets if path.name.endswith(f"-{t}.tar.gz")), None)
    if target is None:
        raise PrivacyError("unknown release target")
    programs = set()
    with tarfile.open(path, "r:gz") as archive:
        for number, member in enumerate(archive, 1):
            if member.isdir():
                continue
            if not member.isfile():
                raise PrivacyError(f"member {number} is a link or special file")
            base = Path(member.name)
            if base.name.startswith("._"):
                raise PrivacyError(f"member {number} is macOS file metadata")
            data = archive.extractfile(member).read()
            try:
                check_member(member.name, data, seen)
            except PrivacyError as error:
                known = base.name.removesuffix(".exe") in LOCTREE | AICX
                label = base.name if known else f"member {number}"
                raise PrivacyError(f"{label}: {error}") from None
            if base.parent.name == "bin" and data:
                programs.add(base.name.removesuffix(".exe"))
    if programs != targets[target]:
        raise PrivacyError("unexpected set of programs")


def release_archives(directory, version):
    archives = sorted(
        p for p in directory.iterdir() if p.name.endswith((".tar.gz", ".zip"))
    )
    pattern = re.compile(
        rf"loctree-{re.escape(version)}-(?:g[0-9a-f]{{7,40}}-)?(.+)\.tar\.gz"
    )
    targets = [m[1] if (m := pattern.fullmatch(p.name)) else None for p in archives]
    if len(targets) != len(TARGETS) or set(targets) != set(TARGETS):
        raise PrivacyError("expected exactly one archive for each release target")
    return archives


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--version", help="require the complete release in one directory"
    )
    parser.add_argument("path", type=Path, nargs="+")
    args = parser.parse_args()
    paths = args.path
    if args.version:
        if len(paths) != 1:
            parser.error("--version takes exactly one directory")
        paths = release_archives(paths[0], args.version)
    seen = set()
    refused = False
    for path in paths:
        try:
            check_archive(path, seen)
        except (OSError, EOFError, tarfile.TarError) as error:
            print(f"REFUSED {path.name}: {type(error).__name__}", file=sys.stderr)
            refused = True
        except PrivacyError as error:
            print(f"REFUSED {path.name}: {error}", file=sys.stderr)
            refused = True
        else:
            print(f"PASS {path.name}")
    return int(refused)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, PrivacyError) as error:
        # Print only controlled text: file names can be private too.
        text = str(error) if isinstance(error, PrivacyError) else type(error).__name__
        print(f"Release privacy check failed: {text}", file=sys.stderr)
        sys.exit(1)
