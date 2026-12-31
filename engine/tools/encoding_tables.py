# generates engine/src/encoding_tables.bin, the tables of the legacy text encodings, from the
# index-*.txt files of the Encoding Standard (https://encoding.spec.whatwg.org/)
#
#     python3 -I engine/tools/encoding_tables.py <directory> engine/src/encoding_tables.bin
#
# layout, all of it little-endian u16 with 0 for a pointer that names nothing: the upper halves
# of the single-byte encodings in the order of SINGLE, jis0208, jis0212, gb18030, euc-kr, big5
# from its first pointer on, the gb18030 ranges as pointer and code point pairs, the katakana of
# iso-2022-jp, then a bit for each big5 pointer whose code point is in plane 2, whose lower half
# the table has

import os
import struct
import sys

SINGLE = """ibm866 iso-8859-2 iso-8859-3 iso-8859-4 iso-8859-5 iso-8859-6 iso-8859-7 iso-8859-8
iso-8859-10 iso-8859-13 iso-8859-14 iso-8859-15 iso-8859-16 koi8-r koi8-u macintosh windows-874
windows-1250 windows-1251 windows-1252 windows-1253 windows-1254 windows-1255 windows-1256
windows-1257 windows-1258 x-mac-cyrillic""".split()

JIS0208 = 11104
JIS0212 = 7211
GB18030 = 23940
EUC_KR = 23750
BIG5 = (942, 19782)
RANGES = 206
KATAKANA = 63


def read(directory, name):
    entries = {}
    with open(os.path.join(directory, f"index-{name}.txt"), encoding="utf-8") as file:
        for line in file:
            if line.strip() and not line.startswith("#"):
                pointer, point = line.split("\t")[:2]
                entries[int(pointer)] = int(point, 16)
    return entries


def table(entries, start, end):
    if min(entries) < start or max(entries) >= end:
        raise ValueError("an index outgrew its table")
    return [entries.get(pointer, 0) for pointer in range(start, end)]


def main():
    if len(sys.argv) != 3:
        raise SystemExit("usage: encoding_tables.py <directory> <output .bin file>")
    directory, output = sys.argv[1:]
    units = []
    for name in SINGLE:
        units += table(read(directory, name), 0, 128)
    units += table(read(directory, "jis0208"), 0, JIS0208)
    units += table(read(directory, "jis0212"), 0, JIS0212)
    units += table(read(directory, "gb18030"), 0, GB18030)
    units += table(read(directory, "euc-kr"), 0, EUC_KR)
    big5 = table(read(directory, "big5"), *BIG5)
    if any(point >> 16 not in (0, 2) or point == 0x20000 for point in big5):
        raise ValueError("big5 has code points the table cannot tell apart")
    units += [point & 0xFFFF for point in big5]
    ranges = sorted(read(directory, "gb18030-ranges").items())
    # the range past the basic plane does not fit and is worked out instead
    if ranges.pop() != (189000, 0x10000) or len(ranges) != RANGES:
        raise ValueError("the gb18030 ranges changed")
    for pointer, point in ranges:
        units += [pointer, point]
    units += table(read(directory, "iso-2022-jp-katakana"), 0, KATAKANA)
    plane = bytearray((len(big5) + 7) // 8)
    for at, point in enumerate(big5):
        plane[at // 8] |= (point >> 17) << (at % 8)
    with open(output, "wb") as file:
        file.write(struct.pack(f"<{len(units)}H", *units) + plane)


main()
