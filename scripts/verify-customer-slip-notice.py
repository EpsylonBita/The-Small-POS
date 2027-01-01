"""Compare two captures of box_tip_slip_goldens_match_the_release.

Run the test on each revision with SLIP_CAPTURE_DIR pointing at a fresh absolute
directory. Run this script with those directories as the two arguments.
"""
from hashlib import sha256
from pathlib import Path
from sys import argv

old, new = map(Path, argv[1:])
goldens = Path(__file__).resolve().parents[1] / "src-tauri/src/receipt_renderer/testdata/box-tip-base-goldens"
notice = "ΔΕΝ ΑΠΟΤΕΛΕΙ ΦΟΡΟΛΟΓΙΚΗ ΑΠΟΔΕΙΞΗ"


def insertion(a, b):
    assert len(b) > len(a)
    start = next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), len(a))
    end = start + len(b) - len(a)
    assert a[start:] == b[end:], "more than one edit"
    return b[start:end]


def pixels(folder, name):
    raw = (folder / name).read_bytes()
    assert sha256(raw).hexdigest() == (folder / name.replace(".raw", ".sha256")).read_text().strip()
    width = int.from_bytes(raw[:4], "little")
    height = int.from_bytes(raw[4:8], "little")
    assert len(raw) == 8 + width * height
    return [raw[i:i+width] for i in range(8, len(raw), width)]


samples = sorted(old.glob("*.html"))
assert len(samples) == 36
bands = {}
for html in samples:
    name = html.stem
    original, updated = html.read_bytes(), (new / html.name).read_bytes()
    line = ('<div style="text-align:center;font-weight:400">' + notice + '</div>').encode()
    assert updated.count(line) == 1 and updated.replace(line, b"") == original, name
    esc = name + ".escpos"
    a, b = (old / esc).read_bytes(), (new / esc).read_bytes()
    # Repeated ESC/POS alignment commands can straddle the insertion boundary.
    delta = insertion(a, b)
    text = bytes(c for c in delta if c >= 128 or c == 32).decode("cp737")
    assert "".join(text.split()) == notice.replace(" ", ""), (name, text)
    for kind in ["bitmap", "ttf"]:
        raw = name + "." + kind + ".raw"
        band = insertion(pixels(old, raw), pixels(new, raw))
        # The inserted glyphs can round one grey level differently at different
        # vertical positions. Outside this band insertion() compares every byte.
        key = (kind, name.split("-")[-1])
        ink = b"".join(band)
        assert any(pixel < 128 for pixel in ink)
        reference = bands.setdefault(key, ink)
        assert len(ink) == len(reference)
        assert all(abs(x - y) <= 1 and (x < 128) == (y < 128)
                   for x, y in zip(ink, reference)), name
    for ext in ["html", "escpos", "bitmap.sha256", "ttf.sha256"]:
        filename = name + "." + ext
        if name.startswith("b449-"):
            # The historical pre-tip comparison is deliberately different.
            continue
        assert (goldens / filename).read_bytes() == (new / filename).read_bytes(), filename
print(f"Verified {len(samples)} slips, four outputs each, only the notice was inserted.")
