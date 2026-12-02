"""Shared helpers for the qsql-zhtw-eval build scripts.

Everything here is pure Python (no third-party imports) so every converter can be
run with `python -I` and an explicit sys.path entry for this directory.
"""
from __future__ import annotations

import hashlib
import json
import re
import unicodedata
from pathlib import Path
from typing import Iterable, Iterator

# ---------------------------------------------------------------------------
# JSONL helpers
# ---------------------------------------------------------------------------

def write_jsonl(path: Path | str, rows: Iterable[dict]) -> int:
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    n = 0
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        for r in rows:
            f.write(json.dumps(r, ensure_ascii=False) + "\n")
            n += 1
    return n


def read_jsonl(path: Path | str) -> Iterator[dict]:
    with open(path, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if line:
                yield json.loads(line)


def sha256_file(path: Path | str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


# ---------------------------------------------------------------------------
# Personal-data scan (spec section 10): 身分證字號, Taiwanese mobile numbers, e-mail
# ---------------------------------------------------------------------------

# ROC national ID: one letter followed by nine digits, not embedded in a longer
# alphanumeric token.
ID_RE = re.compile(r"(?<![A-Za-z0-9])[A-Za-z][0-9]{9}(?![0-9])")
# Taiwanese mobile number: 09 + 8 digits, not embedded in a longer digit run. Ten-digit
# official document numbers written as 第09xxxxxxxx號 are not phone numbers and are excluded.
MOBILE_RE = re.compile(r"(?<![0-9第])09[0-9]{8}(?![0-9號])")
EMAIL_RE = re.compile(
    r"[A-Za-z0-9._%+-]+@[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?"
    r"(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?)*\.[A-Za-z]{2,}"
)
PII_MASK = {
    "email": "［電子郵件已遮蔽］",
    "id": "［身分證字號已遮蔽］",
    "mobile": "［手機號碼已遮蔽］",
}
PII_KINDS = ("email", "id", "mobile")
_PII_PATTERNS = {"email": EMAIL_RE, "id": ID_RE, "mobile": MOBILE_RE}


def find_pii(text: str) -> dict[str, int]:
    """Return a count per PII kind without modifying the text."""
    return {k: len(_PII_PATTERNS[k].findall(text)) for k in PII_KINDS}


def mask_pii(text: str, counts: dict[str, int] | None = None) -> str:
    """Replace every match with a fixed placeholder. `counts` is updated in place."""
    for kind in PII_KINDS:  # e-mail first because it also contains alphanumerics
        rx = _PII_PATTERNS[kind]
        text, n = rx.subn(PII_MASK[kind], text)
        if counts is not None and n:
            counts[kind] = counts.get(kind, 0) + n
    return text


# ---------------------------------------------------------------------------
# Literal-overlap score (spec section 7). NOTE: the OpenCC 繁簡折疊 step is NOT applied
# here (no OpenCC dependency in the build); only NFKC + case folding.
# ---------------------------------------------------------------------------

def _norm_chars(s: str) -> str:
    s = unicodedata.normalize("NFKC", s).lower()
    # keep 漢字 and alphanumerics (str.isalnum covers CJK ideographs, Latin letters, digits)
    return "".join(ch for ch in s if ch.isalnum())


def _bigrams(s: str) -> set[str]:
    return {s[i : i + 2] for i in range(len(s) - 1)}


def overlap_score(query: str, passage: str) -> float:
    q = _norm_chars(query)
    p = _norm_chars(passage)
    qb = _bigrams(q)
    if not qb:
        return 1.0 if (q and q in p) else 0.0
    pb = _bigrams(p)
    return round(len(qb & pb) / len(qb), 4)


# ---------------------------------------------------------------------------
# Script detection (trad / simp / mixed) by distinctive characters.
# Pairs of (simplified, traditional) forms whose simplified form is not an ordinary
# traditional character and vice versa. A rough but adequate heuristic.
# ---------------------------------------------------------------------------

_PAIRS = (
    "国國 这這 们們 个個 为為 来來 时時 会會 说說 对對 发發 经經 动動 产產 业業 长長 见見 电電 "
    "开開 间間 问問 门門 关關 从從 与與 书書 学學 应應 让讓 还還 现現 样樣 实實 头頭 进進 体體 "
    "机機 话話 爱愛 网網 军軍 议議 论論 种種 达達 过過 别別 区區 节節 东東 车車 马馬 鸟鳥 鱼魚 "
    "龙龍 风風 义義 艺藝 阳陽 阴陰 际際 层層 导導 异異 众眾 价價 岁歲 认認 识識 记記 讲講 语語 "
    "词詞 读讀 调調 译譯 计計 设設 许許 诉訴 试試 该該 详詳 课課 谁誰 质質 费費 资資 贸貿 赛賽 "
    "转轉 轻輕 较較 辑輯 输輸 边邊 远遠 选選 适適 迁遷 连連 迟遲 运運 遗遺 邮郵 释釋 铁鐵 银銀 "
    "铜銅 错錯 闭閉 闻聞 阅閱 队隊 阶階 陆陸 随隨 隐隱 难難 雾霧 领領 颜顏 题題 额額 飞飛 饭飯 "
    "饮飲 养養 馆館 驾駕 验驗 骑騎 鲁魯 鸡雞 鸭鴨 鹅鵝 麦麥 齐齊 龟龜 亚亞 币幣 仅僅 仓倉 优優 "
    "伤傷 伦倫 俭儉 倾傾 债債 儿兒 农農 医醫 华華 单單 卖賣 协協 厅廳 历歷 厌厭 参參 双雙 变變 "
    "员員 响響 团團 园園 围圍 图圖 圆圓 圣聖 场場 坏壞 块塊 坚堅 备備 夺奪 奋奮 妇婦 妈媽 娱娛 "
    "婴嬰 孙孫 宝寶 审審 宪憲 宽寬 寻尋 尔爾 尘塵 尽盡 属屬 岛島 师師 带帶 帮幫 广廣 庆慶 库庫 "
    "废廢 张張 弹彈 归歸 当當 彻徹 径徑 态態 总總 恋戀 恶惡 惧懼 惯慣 扩擴 扫掃 执執 扰擾 抚撫 "
    "抢搶 报報 担擔 拟擬 拥擁 择擇 挤擠 挥揮 损損 换換 摄攝 摆擺 摇搖 击擊 数數 断斷 旧舊 显顯 "
    "晓曉 暂暫 术術 权權 杨楊 极極 枪槍 柜櫃 栏欄 树樹 桥橋 检檢 楼樓 欢歡 欧歐 气氣 汉漢 沟溝 "
    "泽澤 浓濃 济濟 浅淺 测測 润潤 涨漲 渐漸 湾灣 满滿 滚滾 滨濱 潜潛 灭滅 灵靈 点點 烂爛 热熱 "
    "爷爺 牵牽 犹猶 独獨 狱獄 猎獵 献獻 环環 疗療 盐鹽 监監 盖蓋 盘盤 矿礦 码碼 砖磚 础礎 硕碩 "
    "确確 礼禮 祸禍 离離 积積 称稱 稳穩 窃竊 竞競 笔筆 笼籠 筑築 签簽 简簡 类類 粮糧 紧緊 纪紀 "
    "纯純 纲綱 纳納 纵縱 纸紙 纹紋 线線 练練 组組 细細 织織 终終 绍紹 结結 绘繪 给給 络絡 绝絕 "
    "统統 继繼 绩績 续續 综綜 绿綠 缩縮 罚罰 罢罷 罗羅 习習 职職 联聯 聪聰 肃肅 肠腸 肤膚 肾腎 "
    "胀脹 胁脅 胆膽 脉脈 脑腦 脸臉 腾騰 舆輿 舰艦 艰艱 艳艷 芦蘆 苏蘇 荐薦 荣榮 药藥 获獲 营營 "
    "萨薩 虑慮 虽雖 蚀蝕 蚁蟻 补補 衬襯 装裝 观觀 规規 觉覺 览覽 谈談 谊誼 谋謀 谓謂 谦謙 谣謠 "
    "谨謹 谱譜 贝貝 贞貞 负負 贡貢 财財 责責 贤賢 败敗 货貨 贩販 贪貪 购購 贬貶 贴貼 贵貴 贷貸 "
    "贺賀 贼賊 赋賦 赌賭 赏賞 赐賜 赔賠 赖賴 赠贈 赢贏 赵趙 赶趕 趋趨 跃躍 践踐 轨軌 轮輪 软軟 "
    "载載 辅輔 辆輛 辈輩 辉輝 辩辯 迈邁 违違 逊遜 递遞 逻邏 遥遙 邓鄧 邹鄒 郑鄭 鉴鑑 针針 钉釘 "
    "钓釣 钟鐘 钢鋼 钥鑰 钦欽 钱錢 钻鑽 铃鈴 铅鉛 铝鋁 铺鋪 链鏈 销銷 锁鎖 锅鍋 锋鋒 锡錫 锣鑼 "
    "锤錘 锦錦 键鍵 锻鍛 镇鎮 镜鏡 闪閃 闯闖 闲閒 闸閘 闹鬧 阀閥 阁閣 阐闡 阔闊 阵陣 陈陳 陕陝 "
    "险險 隶隸 雏雛 项項 顺順 须須 顽頑 顾顧 顿頓 颁頒 颂頌 预預 颇頗 频頻 颖穎 颗顆 飘飄 饥飢 "
    "饰飾 饱飽 饲飼 饶饒 饺餃 饼餅 驱驅 驳駁 驶駛 驻駐 驼駝 骂罵 骄驕 骆駱 骤驟 鲍鮑 鲜鮮 鲸鯨 "
    "鸣鳴 鸽鴿 鹊鵲 鹰鷹 齿齒 龄齡"
)
SIMP_ONLY = frozenset(p[0] for p in _PAIRS.split())
TRAD_ONLY = frozenset(p[1] for p in _PAIRS.split())


def script_counts(text: str) -> tuple[int, int]:
    """(number of simplified-only chars, number of traditional-only chars)."""
    s = t = 0
    for ch in text:
        if ch in SIMP_ONLY:
            s += 1
        elif ch in TRAD_ONLY:
            t += 1
    return s, t


def detect_script(text: str) -> str:
    s, t = script_counts(text)
    if s and t:
        return "mixed"
    if s:
        return "simp"
    return "trad"  # traditional-only chars found, or no distinctive chars at all


# ---------------------------------------------------------------------------
# Deterministic splitting and misc
# ---------------------------------------------------------------------------

def stable_hash(key: str) -> int:
    return int(hashlib.sha1(key.encode("utf-8")).hexdigest()[:8], 16)


def hash_split(key: str, names=("dev", "test")) -> str:
    return names[stable_hash(key) % len(names)]


def percentile(values: list[int | float], pct: float) -> float:
    if not values:
        return 0.0
    vs = sorted(values)
    k = (len(vs) - 1) * pct / 100.0
    lo = int(k)
    hi = min(lo + 1, len(vs) - 1)
    return round(vs[lo] + (vs[hi] - vs[lo]) * (k - lo), 1)


def length_stats(values: list[int]) -> dict:
    return {
        "n": len(values),
        "p50": percentile(values, 50),
        "p95": percentile(values, 95),
        "max": max(values) if values else 0,
        "mean": round(sum(values) / len(values), 1) if values else 0,
    }
