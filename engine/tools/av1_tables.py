# generates engine/src/avif/tables.rs and engine/src/avif/matrices.bin, the constant data of AV1
# intra frames, from the HTML of the AV1 specification (https://aomediacodec.github.io/av1-spec/)
#
#     python3 -I engine/tools/av1_tables.py <specification .html> engine/src/avif
#
# matrices.bin holds the quantizer matrices of levels 0 to 14, for luma and then chroma: the
# lower triangle of the symmetric 32x32 one by rows, then the one 16 wide and 32 high. all other
# sizes are picked from these, and 32x16 is the second turned over
#
# the page is read as untrusted text: every value is a product of integers or a name defined
# here, and a table of another shape, a cdf that does not rise to 32768 or a matrix or scan that
# does not follow its rule stops the generator

import html
import re
import sys
from pathlib import Path

NAMES = {
    "TX_4X4": 0, "TX_8X8": 1, "TX_16X16": 2, "TX_32X32": 3, "TX_64X64": 4, "TX_4X8": 5,
    "TX_8X4": 6, "TX_8X16": 7, "TX_16X8": 8, "TX_16X32": 9, "TX_32X16": 10, "TX_32X64": 11,
    "TX_64X32": 12, "TX_4X16": 13, "TX_16X4": 14, "TX_8X32": 15, "TX_32X8": 16, "TX_16X64": 17,
    "TX_64X16": 18,
}

# the name each table has here, the one it has in the specification, its element and its shape
CDFS = [
    ("Y_MODE", "Default_Intra_Frame_Y_Mode_Cdf", (5, 5, 14)),
    ("UV_MODE", "Default_Uv_Mode_Cfl_Not_Allowed_Cdf", (13, 14)),
    ("UV_MODE_CFL", "Default_Uv_Mode_Cfl_Allowed_Cdf", (13, 15)),
    ("ANGLE_DELTA", "Default_Angle_Delta_Cdf", (8, 8)),
    ("INTRABC", "Default_Intrabc_Cdf", (3,)),
    ("PARTITION_8", "Default_Partition_W8_Cdf", (4, 5)),
    ("PARTITION_16", "Default_Partition_W16_Cdf", (4, 11)),
    ("PARTITION_32", "Default_Partition_W32_Cdf", (4, 11)),
    ("PARTITION_64", "Default_Partition_W64_Cdf", (4, 11)),
    ("PARTITION_128", "Default_Partition_W128_Cdf", (4, 9)),
    ("TX_DEPTH_8", "Default_Tx_8x8_Cdf", (3, 3)),
    ("TX_DEPTH_16", "Default_Tx_16x16_Cdf", (3, 4)),
    ("TX_DEPTH_32", "Default_Tx_32x32_Cdf", (3, 4)),
    ("TX_DEPTH_64", "Default_Tx_64x64_Cdf", (3, 4)),
    ("TX_SPLIT", "Default_Txfm_Split_Cdf", (21, 3)),
    ("FILTER_INTRA_MODE", "Default_Filter_Intra_Mode_Cdf", (6,)),
    ("FILTER_INTRA", "Default_Filter_Intra_Cdf", (22, 3)),
    ("SEGMENT_ID", "Default_Segment_Id_Cdf", (3, 9)),
    ("SKIP", "Default_Skip_Cdf", (3, 3)),
    ("MV_JOINT", "Default_Mv_Joint_Cdf", (5,)),
    ("MV_CLASS", "Default_Mv_Class_Cdf", (2, 12)),
    ("MV_CLASS0_BIT", "Default_Mv_Class0_Bit_Cdf", (3,)),
    ("MV_BIT", "Default_Mv_Bit_Cdf", (10, 3)),
    ("MV_SIGN", "Default_Mv_Sign_Cdf", (3,)),
    ("PALETTE_Y_MODE", "Default_Palette_Y_Mode_Cdf", (7, 3, 3)),
    ("PALETTE_UV_MODE", "Default_Palette_Uv_Mode_Cdf", (2, 3)),
    ("PALETTE_Y_SIZE", "Default_Palette_Y_Size_Cdf", (7, 8)),
    ("PALETTE_UV_SIZE", "Default_Palette_Uv_Size_Cdf", (7, 8)),
    *[
        (f"PALETTE_{size}_{plane.upper()}", f"Default_Palette_Size_{size}_{plane}_Color_Cdf", (5, size + 1))
        for plane in ("Y", "Uv")
        for size in range(2, 9)
    ],
    ("DELTA_Q", "Default_Delta_Q_Cdf", (5,)),
    ("DELTA_LF", "Default_Delta_Lf_Cdf", (5,)),
    ("INTRA_TX_1", "Default_Intra_Tx_Type_Set1_Cdf", (2, 13, 8)),
    ("INTRA_TX_2", "Default_Intra_Tx_Type_Set2_Cdf", (3, 13, 6)),
    ("INTER_TX_1", "Default_Inter_Tx_Type_Set1_Cdf", (2, 17)),
    ("INTER_TX_2", "Default_Inter_Tx_Type_Set2_Cdf", (13,)),
    ("INTER_TX_3", "Default_Inter_Tx_Type_Set3_Cdf", (4, 3)),
    ("CFL_SIGN", "Default_Cfl_Sign_Cdf", (9,)),
    ("CFL_ALPHA", "Default_Cfl_Alpha_Cdf", (6, 17)),
    ("USE_WIENER", "Default_Use_Wiener_Cdf", (3,)),
    ("USE_SGRPROJ", "Default_Use_Sgrproj_Cdf", (3,)),
    ("RESTORATION_TYPE", "Default_Restoration_Type_Cdf", (4,)),
    ("ALL_ZERO", "Default_Txb_Skip_Cdf", (4, 5, 13, 3)),
    ("EOB_16", "Default_Eob_Pt_16_Cdf", (4, 2, 2, 6)),
    ("EOB_32", "Default_Eob_Pt_32_Cdf", (4, 2, 2, 7)),
    ("EOB_64", "Default_Eob_Pt_64_Cdf", (4, 2, 2, 8)),
    ("EOB_128", "Default_Eob_Pt_128_Cdf", (4, 2, 2, 9)),
    ("EOB_256", "Default_Eob_Pt_256_Cdf", (4, 2, 2, 10)),
    ("EOB_512", "Default_Eob_Pt_512_Cdf", (4, 2, 11)),
    ("EOB_1024", "Default_Eob_Pt_1024_Cdf", (4, 2, 12)),
    ("EOB_EXTRA", "Default_Eob_Extra_Cdf", (4, 5, 2, 9, 3)),
    ("DC_SIGN", "Default_Dc_Sign_Cdf", (4, 2, 3, 3)),
    ("BASE_EOB", "Default_Coeff_Base_Eob_Cdf", (4, 5, 2, 4, 4)),
    ("BASE", "Default_Coeff_Base_Cdf", (4, 5, 2, 42, 5)),
    ("RANGE", "Default_Coeff_Br_Cdf", (4, 5, 2, 21, 5)),
]
OTHERS = [
    ("DC_QUANT", "Dc_Qlookup", "i32", (3, 256)),
    ("AC_QUANT", "Ac_Qlookup", "i32", (3, 256)),
    ("FILTER_INTRA_TAPS", "Intra_Filter_Taps", "i32", (5, 8, 7)),
    ("ANGLE_STEPS", "Dr_Intra_Derivative", "i32", (90,)),
    ("CDEF_UV_DIRECTION", "Cdef_Uv_Dir", "u8", (2, 2, 8)),
    ("CDEF_DIRECTIONS", "Cdef_Directions", "isize", (8, 2, 2)),
    ("UPSCALE_FILTER", "Upscale_Filter", "i32", (64, 8)),
    ("SELF_GUIDED", "Sgr_Params", "u32", (16, 4)),
    ("GAUSSIAN", "Gaussian_Sequence", "i32", (2048,)),
]
SHAPES = [(1, 1), (0, 1), (1, 0)]


def read(page):
    tables = {}
    for block in re.findall(r"<pre[^>]*>(.*?)</pre>", page, re.S):
        text = html.unescape(re.sub(r"<[^>]+>", "", block))
        text = re.sub(r"/\*.*?\*/|//[^\n]*", "", text, flags=re.S)
        for found in re.finditer(r"([A-Z]\w*)\s*((?:\[[^\]]*\]\s*)+)=\s*\{", text):
            depth, end = 0, found.end() - 1
            while True:
                depth += {"{": 1, "}": -1}.get(text[end], 0)
                end += 1
                if depth == 0:
                    break
            tables[found[1]] = text[found.end() - 1 : end]
    return tables


def value(text):
    product = 1
    for factor in text.split("*"):
        factor = factor.strip()
        product *= NAMES[factor] if factor in NAMES else int(factor)
    return product


def numbers(text, count):
    values = [value(part) for part in re.split(r"[{},]", text) if part.strip()]
    if len(values) != count:
        raise ValueError(f"{len(values)} values where {count} belong")
    return values


def size(shape):
    total = 1
    for side in shape:
        total *= side
    return total


def check_cdfs(name, values, length):
    for start in range(0, len(values), length):
        row = values[start : start + length]
        if row[-2:] != [32768, 0] or any(a > b for a, b in zip(row[:-2], row[1:-1])) or row[0] <= 0:
            raise ValueError(f"{name} holds {row}")


def nested(values, shape):
    if not shape:
        return str(values[0])
    step = len(values) // shape[0]
    return "[" + ", ".join(nested(values[at : at + step], shape[1:]) for at in range(0, len(values), step)) + "]"


def rust(name, kind, values, shape):
    for side in reversed(shape):
        kind = f"[{kind}; {side}]"
    lines, line = [], ""
    for word in nested(values, shape).split(" "):
        if line and len(line) + 1 + len(word) > 96:
            lines.append(line)
            line = word
        else:
            line = f"{line} {word}" if line else word
    lines.append(line)
    body = "\n".join("    " + line for line in lines)
    return f"#[rustfmt::skip]\npub(super) static {name}: {kind} =\n{body};\n"


# diagonals from the corner on, those of a wide block run up to the right, those of a tall one
# down to the left, and those of a square one take turns
def default_scan(width, height):
    order = []
    for diagonal in range(width + height - 1):
        cells = [
            (diagonal - x) * width + x
            for x in range(width)
            if 0 <= diagonal - x < height
        ]
        down = width < height or (width == height and diagonal % 2 == 1)
        order += reversed(cells) if down else cells
    return order


def check_scans(tables):
    for name, text in tables.items():
        found = re.fullmatch(r"(Default|Mrow|Mcol)_Scan_(\d+)x(\d+)", name)
        if not found:
            continue
        width, height = int(found[2]), int(found[3])
        rows = list(range(width * height))
        wanted = {
            "Default": default_scan(width, height),
            "Mrow": rows,
            "Mcol": sorted(rows, key=lambda at: (at % width, at // width)),
        }[found[1]]
        if numbers(text, width * height) != wanted:
            raise ValueError(f"{name} follows another order")


def matrices(tables):
    values = numbers(tables["Quantizer_Matrix"], 15 * 2 * 3344)
    offsets = numbers(tables["Qm_Offset"], 19)
    widths, heights = (numbers(tables[name], 19) for name in ("Tx_Width", "Tx_Height"))
    packed = bytearray()
    for start in range(0, len(values), 3344):
        found = values[start : start + 3344]
        square, tall = found[336 : 336 + 1024], found[1680 : 1680 + 512]
        for width, height, offset in zip(widths, heights, offsets):
            width, height = min(width, 32), min(height, 32)
            for y in range(height):
                for x in range(width):
                    across, down = 32 // width, 32 // height
                    if width == height:
                        wanted = square[(y * down + (down - 1) // 2) * 32 + x * across + (across - 1) // 2]
                    else:
                        if width > height:
                            u, v, short, long = y, x, height, width
                        else:
                            u, v, short, long = x, y, width, height
                        across, down = 16 // short, 32 // long
                        wanted = tall[(v * down + (down - 1) // 2) * 16 + u * across + (across - 1) // 2]
                    if found[offset + y * width + x] != wanted:
                        raise ValueError(f"matrix {start // 3344} at {width}x{height} is not picked from a larger one")
        for y in range(32):
            packed += bytes(square[y * 32 : y * 32 + y + 1])
        packed += bytes(tall)
    return bytes(packed)


# where a coefficient is in its block and the block's proportions give its first context
def base_contexts(tables):
    values = numbers(tables["Coeff_Base_Ctx_Offset"], 19 * 25)
    widths, heights = (numbers(tables[name], 19) for name in ("Tx_Width", "Tx_Height"))
    chosen = {}
    for at, (width, height) in enumerate(zip(widths, heights)):
        kind = 0 if width == height else 1 if width < height else 2
        for y in range(min(height, 5)):
            for x in range(min(width, 5)):
                context = values[at * 25 + y * 5 + x]
                if chosen.setdefault((kind, y, x), context) != context:
                    raise ValueError("blocks of one shape have different contexts")
    return [chosen[kind, y, x] for kind in range(3) for y in range(5) for x in range(5)]


def main():
    source, output = Path(sys.argv[1]), Path(sys.argv[2])
    tables = read(source.read_text(encoding="utf-8"))
    parts = [
        "// the constant data of AV1 intra frames, generated by tools/av1_tables.py from the AV1\n"
        "// specification: first the cumulative distributions, each row of which ends in 32768 and the\n"
        "// count of the symbols read with it, then the steps, taps and noise of the other processes\n"
    ]
    for name, known_as, shape in CDFS:
        values = numbers(tables[known_as], size(shape))
        check_cdfs(known_as, values, shape[-1])
        parts.append(rust(name, "u16", values, shape))
    for name, known_as, kind, shape in OTHERS:
        parts.append(rust(name, kind, numbers(tables[known_as], size(shape)), shape))
    for name, rises in (("Dc_Qlookup", True), ("Ac_Qlookup", True)):
        values = numbers(tables[name], 768)
        if any(a > b for at in range(0, 768, 256) for a, b in zip(values[at : at + 255], values[at + 1 : at + 256])):
            raise ValueError(f"{name} falls")
    if any(sum(row) != 128 for row in zip(*[iter(numbers(tables["Upscale_Filter"], 512))] * 8)):
        raise ValueError("an upscaling filter does not sum to 128")
    if any(sum(row) != 16 for row in zip(*[iter(numbers(tables["Intra_Filter_Taps"], 280))] * 7)):
        raise ValueError("a filter intra row does not sum to 16")
    weights = [
        weight
        for side in (4, 8, 16, 32, 64)
        for weight in numbers(tables[f"Sm_Weights_Tx_{side}x{side}"], side)
    ]
    parts.append(
        "// the weights of blocks 4, 8, 16, 32 and 64 long, those of each from its length less 4 on\n"
        + rust("SMOOTH_WEIGHTS", "u32", weights, (124,))
    )
    parts.append(
        "// by a block's proportions, square, tall and wide, and the row and column up to 4\n"
        + rust("BASE_CONTEXTS", "u8", base_contexts(tables), (3, 5, 5))
    )
    check_scans(tables)
    (output / "tables.rs").write_text("\n".join(parts), encoding="utf-8", newline="\n")
    (output / "matrices.bin").write_bytes(matrices(tables))


main()
