#!/usr/bin/env python3
"""Write a small demo note collection for the gouchen promo video.

The script creates a Joplin JEX archive with twelve short notes (English and
Chinese) and a sources.yaml that points at it. The demo index is built by the
real `gc import` and `gc jobs run` commands; nothing in the video is mocked.

    python tools/promo/make_demo_notes.py --out /tmp/gouchen-demo
"""
import argparse
import io
import os
import tarfile

NOTES = [
    (
        "n01",
        "河边的学校：一位乡村教师四十年的日记",
        "2025-03-11T09:00:00Z",
        "他从一九七八年开始记，直到去年冬天。日记写在学生的作业本背面，一年一本，一共四十三本。\n\n"
        "学校撤并那天，他把它们装进两个纸箱，骑了六公里山路，寄给了县里的档案馆。\n\n"
        "档案馆的人问他为什么记得这么细。他说，山里没有报纸，孩子哪天没来，家里出了什么事，"
        "总要有人写下来。",
    ),
    (
        "n02",
        "The Bookshop That Only Sells Books About Rivers",
        "2025-07-19T10:30:00Z",
        "The sign is hand-painted in Chinese, and the owner keeps a row of chairs by the window "
        "for people who just want to sit and read.\n\n"
        "Every book on the shelves is about rivers: maps, travel journals, a slim history of the "
        "town's old ferry. Nothing is wrapped in plastic. The owner says a book should be opened "
        "before it is bought.",
    ),
    (
        "n03",
        "京都的读书笔记：一间只卖环境书的小店",
        "2026-04-03T13:15:00Z",
        "下午去了鸭川边那家小店，木头招牌写得很随意。老板说椅子是给只看不买的人准备的。\n\n"
        "店里只放与环境、河流和散步有关的书。买了本王尔德的旧版，回来在电车上读了一路。",
    ),
    (
        "n04",
        "Why RSS Is Still Alive",
        "2025-11-20T08:00:00Z",
        "Feeds are the last place where the reader chooses the order and the editor cannot whisper. "
        "No algorithm, no infinite scroll.\n\n"
        "I still keep forty feeds in one reader. Most mornings I read five articles, mark the rest "
        "read, and close the lid. Nothing is trying to keep me there.",
    ),
    (
        "n05",
        "为什么 RSS 还没有死",
        "2025-11-22T09:30:00Z",
        "订阅器是最后一块由读者自己决定顺序的地方。没有推荐算法，没有无限滚动，没有谁想让你多待一会儿。\n\n"
        "我的阅读器里还留着四十个订阅源。每天早上读五篇，其余的标成已读，然后合上电脑。",
    ),
    (
        "n06",
        "The Case Against Coffee Freshness",
        "2026-02-08T07:45:00Z",
        "Coffee goes stale in days, but the acids you taste in a fresh roast mellow out over the "
        "first two weeks.\n\n"
        "I started keeping a bag on the shelf for ten days before grinding it. The cup is rounder "
        "and sweeter, and the sour edge at the back of the tongue is gone.",
    ),
    (
        "n07",
        "咖啡豆别放冰箱：一个我固执了十年的习惯",
        "2026-01-21T07:30:00Z",
        "冰箱里的水汽会让豆子结块，磨出来直接从刀盘里喷出来。\n\n"
        "后来读到一篇说酸度会在两周内变柔和，才知道我一直喝得太新鲜。现在买回来的豆子都要在架子上放十天。",
    ),
    (
        "n08",
        "The Night Train to Tromsø",
        "2025-02-14T22:10:00Z",
        "The berths are narrow, the heating is loud, and somewhere after two in the morning, the "
        "corridor becomes a conversation.\n\n"
        "A woman from Narvik passes around a paper bag of cinnamon buns. The train stops for "
        "twenty minutes at a station with no name I can read, and everyone steps out into the snow "
        "to look at the sky.",
    ),
    (
        "n09",
        "那个小城的图书馆把旧照片扫描了两万张",
        "2025-10-05T16:00:00Z",
        "馆员用了三年，把镇上每一张能找到的旧照片编了号：谁家结婚、谁家盖房、第一辆汽车进镇那天。\n\n"
        "扫描仪是二手的，夜里不关。照片背面的人名也一起录进了数据库，现在搜一个姓氏就能看见半个镇子的历史。",
    ),
    (
        "n10",
        "A Quiet Riot: the library that digitized its town",
        "2025-10-09T18:20:00Z",
        "Every photograph they could find, numbered: a wedding, a house going up, the first car "
        "that ever drove into town.\n\n"
        "The scanner was second-hand and never turned off at night. The names written on the backs "
        "went into the database too.",
    ),
    (
        "n11",
        "周六的菜市场",
        "2026-05-30T19:00:00Z",
        "周六七点去，摊位前排队的人都是附近的。菜比超市便宜一半，但要自带袋子。\n\n"
        "卖豆腐的阿姨记得我喜欢的嫩度，每次都会多切一小块。回家路上看见河面起雾，卖鱼的船刚靠岸。",
    ),
    (
        "n12",
        "How I Learned to Stop Worrying About the Printer",
        "2024-08-30T11:00:00Z",
        "It jammed every time I actually needed it, and never once when I tested it the night before.\n\n"
        "Now I keep one spare toner cartridge and print the boarding pass at the office. The "
        "printer and I have an understanding: neither of us makes promises.",
    ),
]


def _add(tar, name, data):
    info = tarfile.TarInfo(name)
    payload = data.encode("utf-8")
    info.size = len(payload)
    info.mode = 0o644
    info.mtime = 0
    tar.addfile(info, io.BytesIO(payload))


def write_jex(path):
    with tarfile.open(path, "w", format=tarfile.USTAR_FORMAT) as tar:
        notebook = "Notes\n\nid: nb1\nparent_id: \ntype_: 2\nmarkup_language: 1\n"
        _add(tar, "nb1.md", notebook)
        for nid, title, stamp, body in NOTES:
            text = (
                f"{title}\n\n{body}\n\n"
                f"id: {nid}\nparent_id: nb1\ntype_: 1\nmarkup_language: 1\n"
                f"created_time: {stamp}\nupdated_time: {stamp}\nsource_url: \n"
                "encryption_applied: 0\nis_conflict: 0\ndeleted_time: 0\n"
            )
            _add(tar, f"{nid}.md", text)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", default=os.path.join(os.environ.get("TEMP", "/tmp"), "gouchen-demo"))
    args = parser.parse_args()
    os.makedirs(args.out, exist_ok=True)
    jex = os.path.join(args.out, "notes.jex")
    write_jex(jex)
    config = os.path.join(args.out, "sources.yaml")
    with open(config, "w", encoding="utf-8") as fh:
        fh.write(
            "corpus_dir: " + args.out.replace("\\", "/") + "\n"
            "sources:\n"
            "  - type: joplin-lite\n"
            "    name: joplin\n"
            "    path: " + jex.replace("\\", "/") + "\n"
            "fetch:\n"
            "  auto_queue: false\n"
        )
    print(jex)
    print(config)


if __name__ == "__main__":
    main()
