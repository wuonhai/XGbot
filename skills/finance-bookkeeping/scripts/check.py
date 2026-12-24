"""只读复算已标准化的期间汇总（整数分精度，零外部依赖）。用法见 references/tests.md。"""
import json
import re
import sys
from datetime import date
from pathlib import Path


def require(ok, message):
    if not ok:
        raise ValueError(message)


def unique_pairs(items):
    result = {}
    for key, value in items:
        require(key not in result, f"重复字段 {key}")
        result[key] = value
    return result


def fields(obj, names, context):
    require(isinstance(obj, dict), f"{context} 应为对象")
    diff = set(names.split()) ^ set(obj)
    require(not diff, f"{context} 缺少或多出字段 {sorted(diff)}")


def cents(value, signed=False):
    require(isinstance(value, str) and re.fullmatch(r"-?[0-9]+(?:\.[0-9]{1,2})?", value),
            "金额请用元的十进制字符串，最多两位小数，不带千位逗号")
    whole, _, part = value.lstrip("-").partition(".")
    amount = int(whole) * 100 + int(part.ljust(2, "0"))
    if value.startswith("-"):
        amount = -amount
    require(signed or amount >= 0, "该项不能为负数")
    return amount


def money(n):
    return f"{'-' if n < 0 else ''}{abs(n)//100}.{abs(n)%100:02d}"


def rows(items, columns):
    require(isinstance(items, list), "明细应为数组")
    seen = set()
    for item in items:
        fields(item, "id " + columns, "明细")
        key = item["id"]
        require(isinstance(key, str) and key and key.strip() == key, "编号须为非空字符串且首尾无空格")
        require(key not in seen, f"重复编号 {key}，请先核对来源")
        seen.add(key)
        yield key, item


def calculate(data):
    fields(data, "start end accounts settlements revenue member credit offset", "期间")
    for day in (data["start"], data["end"]):
        require(isinstance(day, str) and date.fromisoformat(day).isoformat() == day,
                "日期请用 YYYY-MM-DD")
    require(data["start"] <= data["end"], "起始日不能晚于截止日")
    result = {"期间": [data["start"], data["end"]], "账户": {}, "结算未分摊": {}}
    pending = []
    total = {"actual": 0, "transit": 0}
    require(data["accounts"], "至少提供一个账户")
    for key, item in rows(data["accounts"], "kind opening inflow outflow reference actual"):
        kind = item["kind"]
        require(kind in total, f"{key} 账户类型错误")
        end = cents(item["opening"], True) + cents(item["inflow"]) - cents(item["outflow"])
        total[kind] += end
        line = {"期末": money(end)}
        if end < 0:
            pending.append(key + " 期末负余额")
        for field, label in (("reference", "原表"), ("actual", "实有或平台对账单")):
            value = item[field]
            diff = None if value is None else end - cents(value, True)
            line["减" + label] = None if diff is None else money(diff)
            if diff is None or diff:
                pending.append(key + (" 缺" if diff is None else " 差异见") + label)
        result["账户"][key] = line
    result.update({"实际账户账面": money(total["actual"]), "在途": money(total["transit"]),
                   "所列资金合计": money(sum(total.values()))})
    for key, item in rows(data["settlements"], "gross net fee allocations"):
        gross = cents(item["gross"])
        require(gross > 0 and gross == cents(item["net"]) + cents(item["fee"]),
                f"{key} 结算毛额须为正且等于净额加手续费")
        require(isinstance(item["allocations"], list), "分摊须为数组")
        amounts = [cents(n) for n in item["allocations"]]
        left = gross - sum(amounts)
        require(all(n > 0 for n in amounts) and left >= 0, f"{key} 分摊须为正且不能超额")
        result["结算未分摊"][key] = money(left)
        if left:
            pending.append(key + " 到账待对应")
    rev = data["revenue"]
    fields(rev, "system external", "营业")
    known = sum(cents(n, True) for n in rev.values() if n is not None)
    complete = None not in rev.values()
    result["已知营业"] = money(known) if any(n is not None for n in rev.values()) else None
    result["营业额"] = money(known) if complete else None
    if not complete:
        pending.append("营业资料不完整")
    offset = cents(data["offset"])
    for key, label, plus, minus in (("member", "会员本金", "topups", "spent refunds"),
                                    ("credit", "挂账应收", "sales", "receipts")):
        row = data[key]
        fields(row, f"opening adjustment {plus} {minus}", key)
        if key == "member":
            change = 0
            for event_id, topup in rows(row[plus], "amount"):
                amount = cents(topup["amount"])
                require(amount > 0, f"{event_id} 有效充值必须大于零")
                change += amount
        else:
            change = cents(row[plus])
        change += cents(row["adjustment"], True) - offset - sum(cents(row[k]) for k in minus.split())
        result[label + "净变动"] = money(change)
        opening = row["opening"]
        end = None if opening is None else cents(opening) + change
        result[label + "期末"] = None if end is None else money(end)
        if end is None or end < 0:
            pending.append(label + (" 缺基准" if end is None else " 负余额，核对抵还及扣减"))
    result["待核"] = pending
    return result


if __name__ == "__main__":
    try:
        require(len(sys.argv) == 2, "用法 python -B scripts/check.py assets/example.json")
        source = Path(sys.argv[1]).read_text(encoding="utf-8-sig")
        print(json.dumps(calculate(json.loads(source, object_pairs_hook=unique_pairs)),
                         ensure_ascii=False, indent=2))
    except (OSError, ValueError, TypeError) as error:
        sys.exit(f"无法复算，{error}")
