#!/usr/bin/env python3
"""基准 CSV 汇总：每场景取 5 次中位数，给出候选/上游比率。

用法：python3 scripts/bench-summary.py .state/bench-full.csv
比率 >1.2 即候选慢于上游 20% 以上（需要定位瓶颈），<0.85 视为候选更快。
"""
import csv
import statistics
import sys

FIELDS = ("wall", "user", "sys", "rss")
ORDER = ("create1", "create5", "detail", "examine", "assemble", "rgrow",
         "reshtotal", "monitor", "stop", "zero")


def load(path):
    rows = list(csv.DictReader(open(path)))
    groups = {}
    for row in rows:
        groups.setdefault((row["scenario"], row["variant"]), []).append(row)
    return groups


def median(rows, field):
    return statistics.median(float(row[field]) for row in rows)


def main():
    path = sys.argv[1] if len(sys.argv) > 1 else ".state/bench-full.csv"
    groups = load(path)
    scenes = [s for s in ORDER if (s, "up") in groups]
    scenes += sorted({s for (s, _) in groups} - set(scenes))
    print(f"{'场景':<11}{'样本':>4}  {'上游 wall':>10}{'候选 wall':>11}{'比率':>7}"
          f"{'上游 cpu':>9}{'候选 cpu':>9}{'上游 rss':>10}{'候选 rss':>10}")
    for scene in scenes:
        up, ca = groups[(scene, "up")], groups.get((scene, "ca"), [])
        if not ca:
            continue
        uw, cw = median(up, "wall"), median(ca, "wall")
        uc = median(up, "user") + median(up, "sys")
        cc = median(ca, "user") + median(ca, "sys")
        ur, cr = median(up, "rss"), median(ca, "rss")
        print(f"{scene:<11}{len(up):>4}  {uw:>10.4f}{cw:>11.4f}{cw / uw:>7.2f}"
              f"{uc:>9.3f}{cc:>9.3f}{ur:>10.0f}{cr:>10.0f}")
    print("\n原始样本（wall 秒）：")
    for scene in scenes:
        for variant in ("up", "ca"):
            rows = groups.get((scene, variant), [])
            if rows:
                values = " ".join(f"{float(r['wall']):.4f}" for r in rows)
                rcs = ",".join(r["rc"] for r in rows)
                print(f"  {scene:<11}{variant:<4} {values:<46} rc={rcs}")


if __name__ == "__main__":
    main()
