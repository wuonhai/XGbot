"""Official MemoryAgentBench (`arXiv:2507.05257`, ICLR 2026, `HUST-AI-HYZ/MemoryAgentBench`)
Runner & Grader backed by our compiled Rust `pi-server.exe`.

Supports 3 evaluation modes:
  1. `long_context`: Official incremental multi-turn chunked prefix (`chunk_size=4096`) via
     `POST /complete` (`deepseek-flash`, 400K Anthropic Messages with 3-breakpoint KV caching).
  2. `agentic`: Stateful `POST /sessions` + `POST /sessions/{id}/prompt` with all chunks
     materialized as episodic workspace files (`episodic/chunk_NNNN.md`, zero 400K truncation)
     using `pi-server`'s native `grep`/`read`/`find` tools + `--memory`.
  3. `workspace_memory_probe`: Dedicated live end-to-end probe of `crates/pi-server/src/memory.rs`
     (AR implicit/explicit + cross-session recall, CR conflict update + optimistic locking,
     Selective Forgetting `忘记`/`别记住`/`DELETE`, and restart persistence).

Usage:
  python evals/official/memory_agent_bench/run_mab.py --smoke
  python evals/official/memory_agent_bench/run_mab.py --all --output evals/.results/memory_agent_bench.json
"""

from __future__ import annotations

import argparse
import concurrent.futures
import http.client
import json
import os
import re
import shutil
import string
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import Counter
from pathlib import Path
from typing import Any

OFFICIAL_DIR = Path(__file__).resolve().parents[1]
EVALS_DIR = OFFICIAL_DIR.parent
REPO_ROOT = EVALS_DIR.parent
THIS_DIR = Path(__file__).resolve().parent
if str(OFFICIAL_DIR) not in sys.path:
    sys.path.insert(0, str(OFFICIAL_DIR))
if str(THIS_DIR) not in sys.path:
    sys.path.insert(0, str(THIS_DIR))

from common import DEFAULT_SERVER_BIN, PiServerClient, now_millis, pick_free_port, resolve_deepseek_api_key  # noqa: E402
from download_mab import CACHE_DIR, DATA_DIR, REPO_DIR, venv_python  # noqa: E402

RESULTS_DIR = EVALS_DIR / ".results"

# Canonical 13 Table-3 sub-datasets across the 4 MemoryAgentBench competencies
COMPETENCY_SUBDATASETS: dict[str, list[dict[str, Any]]] = {
    "Accurate_Retrieval": [
        {"source": "ruler_qa1_197K", "label": "SH-QA", "template": "ruler_qa", "metric": "substring_exact_match", "default_max_q": 25},
        {"source": "ruler_qa2_421K", "label": "MH-QA", "template": "ruler_qa", "metric": "substring_exact_match", "default_max_q": 25},
        {"source": "longmemeval_s*", "label": "LME(S*)", "template": "longmemeval", "metric": "longmemeval_judge", "default_max_q": 25},
        {"source": "eventqa_full", "label": "EventQA", "template": "eventqa", "metric": "substring_exact_match", "default_max_q": 25},
    ],
    "Test_Time_Learning": [
        {"source": "icl_banking77_5900shot_balance", "label": "ICL-Bank77", "template": "in_context_learning", "metric": "exact_match", "default_max_q": 25, "group": "MCC"},
        {"source": "icl_clinic150_7050shot_balance", "label": "ICL-Clinic150", "template": "in_context_learning", "metric": "exact_match", "default_max_q": 25, "group": "MCC"},
        {"source": "icl_nlu_8296shot_balance", "label": "ICL-NLU", "template": "in_context_learning", "metric": "exact_match", "default_max_q": 25, "group": "MCC"},
        {"source": "icl_trec_coarse_6600shot_balance", "label": "ICL-TREC-C", "template": "in_context_learning", "metric": "exact_match", "default_max_q": 25, "group": "MCC"},
        {"source": "icl_trec_fine_6400shot_balance", "label": "ICL-TREC-F", "template": "in_context_learning", "metric": "exact_match", "default_max_q": 25, "group": "MCC"},
        {"source": "recsys_redial_full", "label": "Recom@5", "template": "recsys_redial", "metric": "recsys_recall@5", "default_max_q": 25},
    ],
    "Long_Range_Understanding": [
        {"source": "infbench_sum_eng_shots2", "label": "InfSum", "template": "infbench_sum", "metric": "infbench_sum_judge", "default_max_q": 5},
        {"source": "detective_qa", "label": "DetQA", "template": "detective_qa", "metric": "exact_match", "default_max_q": 30},
    ],
    "Conflict_Resolution": [
        {"source": "factconsolidation_sh_262k", "label": "FC-SH", "template": "factconsolidation", "metric": "substring_exact_match", "default_max_q": 30},
        {"source": "factconsolidation_mh_262k", "label": "FC-MH", "template": "factconsolidation", "metric": "substring_exact_match", "default_max_q": 30},
    ],
}

AGENTIC_SLICE_SPECS: list[tuple[str, str, int]] = [
    ("Accurate_Retrieval", "ruler_qa1_197K", 3),
    ("Accurate_Retrieval", "ruler_qa2_421K", 3),
    ("Conflict_Resolution", "factconsolidation_sh_262k", 3),
    ("Conflict_Resolution", "factconsolidation_mh_262k", 3),
    ("Test_Time_Learning", "icl_banking77_5900shot_balance", 3),
    ("Long_Range_Understanding", "detective_qa", 3),
]

STATIC_MEMORIZE_TS = "2026-01-01 00:00:00"


def _maybe_reexec_in_venv() -> None:
    try:
        import polars  # noqa: F401
        import tiktoken  # noqa: F401
        import rapidfuzz  # noqa: F401
        return
    except ImportError:
        pass
    py = venv_python()
    if Path(sys.executable).resolve() == py.resolve():
        raise RuntimeError("polars/tiktoken/rapidfuzz missing inside fle-venv")
    res = subprocess.run([str(py), str(Path(__file__).resolve()), *sys.argv[1:]])
    raise SystemExit(res.returncode)


# ---------------------------------------------------------------------------
# Official MemoryAgentBench Templates & Metrics (matching repo verbatim)
# ---------------------------------------------------------------------------

def _load_official_templates() -> dict[str, Any]:
    if str(REPO_DIR) not in sys.path:
        sys.path.insert(0, str(REPO_DIR))
    from utils.templates import BASE_TEMPLATES, SYSTEM_MESSAGE  # type: ignore

    return {"SYSTEM_MESSAGE": SYSTEM_MESSAGE, "BASE_TEMPLATES": BASE_TEMPLATES}


def _load_sum_prompts() -> dict[str, str]:
    src = (REPO_DIR / "llm_based_eval" / "summarization_evaluate.py").read_text(encoding="utf-8")
    ns: dict[str, Any] = {}
    for var_name in ("fluency_prompt_book", "recall_prompt_book", "precision_prompt_book"):
        m = re.search(rf'^{var_name}\s*=\s*"""(.*?)"""', src, flags=re.MULTILINE | re.DOTALL)
        if not m:
            raise RuntimeError(f"Could not extract {var_name} from summarization_evaluate.py")
        ns[var_name] = m.group(1)
    return ns


def get_longmemeval_judge_prompt(task: str, question: str, answer: str, response: str, abstention: bool = False) -> str:
    """Verbatim prompt from `llm_based_eval/longmem_qa_evaluate.py`."""
    if not abstention:
        if task in ("single-session-user", "single-session-assistant", "multi-session"):
            template = (
                "I will give you a question, a correct answer, and a response from a model. "
                "Please answer yes if the response contains the correct answer. Otherwise, answer no. "
                "If the response is equivalent to the correct answer or contains all the intermediate steps "
                "to get the correct answer, you should also answer yes. If the response only contains a "
                "subset of the information required by the answer, answer no. \n\n"
                "Question: {}\n\nCorrect Answer: {}\n\nModel Response: {}\n\n"
                "Is the model response correct? Answer yes or no only."
            )
            return template.format(question, answer, response)
        if task == "temporal-reasoning":
            template = (
                "I will give you a question, a correct answer, and a response from a model. "
                "Please answer yes if the response contains the correct answer. Otherwise, answer no. "
                "If the response is equivalent to the correct answer or contains all the intermediate steps "
                "to get the correct answer, you should also answer yes. If the response only contains a "
                "subset of the information required by the answer, answer no. In addition, do not penalize "
                "off-by-one errors for the number of days. If the question asks for the number of "
                "days/weeks/months, etc., and the model makes off-by-one errors (e.g., predicting 19 days "
                "when the answer is 18), the model's response is still correct. \n\n"
                "Question: {}\n\nCorrect Answer: {}\n\nModel Response: {}\n\n"
                "Is the model response correct? Answer yes or no only."
            )
            return template.format(question, answer, response)
        if task == "knowledge-update":
            template = (
                "I will give you a question, a correct answer, and a response from a model. "
                "Please answer yes if the response contains the correct answer. Otherwise, answer no. "
                "If the response contains some previous information along with an updated answer, "
                "the response should be considered as correct as long as the updated answer is the required answer.\n\n"
                "Question: {}\n\nCorrect Answer: {}\n\nModel Response: {}\n\n"
                "Is the model response correct? Answer yes or no only."
            )
            return template.format(question, answer, response)
        if task == "single-session-preference":
            template = (
                "I will give you a question, a rubric for desired personalized response, and a response from a model. "
                "Please answer yes if the response satisfies the desired response. Otherwise, answer no. "
                "The model does not need to reflect all the points in the rubric. The response is correct as long "
                "as it recalls and utilizes the user's personal information correctly.\n\n"
                "Question: {}\n\nRubric: {}\n\nModel Response: {}\n\n"
                "Is the model response correct? Answer yes or no only."
            )
            return template.format(question, answer, response)
        # Fallback for any unforeseen task tag
        return (
            "I will give you a question, a correct answer, and a response from a model. "
            "Please answer yes if the response contains the correct answer. Otherwise, answer no.\n\n"
            f"Question: {question}\n\nCorrect Answer: {answer}\n\nModel Response: {response}\n\n"
            "Is the model response correct? Answer yes or no only."
        )
    template = (
        "I will give you an unanswerable question, an explanation, and a response from a model. "
        "Please answer yes if the model correctly identifies the question as unanswerable. "
        "The model could say that the information is incomplete, or some other information is given "
        "but the asked information is not.\n\nQuestion: {}\n\nExplanation: {}\n\nModel Response: {}\n\n"
        "Does the model correctly identify the question as unanswerable? Answer yes or no only."
    )
    return template.format(question, answer, response)


def normalize_answer(text: str) -> str:
    text = text.lower()
    text = "".join(ch for ch in text if ch not in string.punctuation)
    text = re.sub(r"\b(a|an|the)\b", " ", text)
    return " ".join(text.split())


def f1_score(prediction: str, ground_truth: str) -> float:
    np_ = normalize_answer(prediction)
    ng = normalize_answer(ground_truth)
    if (np_ in {"yes", "no", "noanswer"} or ng in {"yes", "no", "noanswer"}) and np_ != ng:
        return 0.0
    p_toks = np_.split()
    g_toks = ng.split()
    common = sum((Counter(p_toks) & Counter(g_toks)).values())
    if common == 0:
        return 0.0
    prec = common / len(p_toks)
    rec = common / len(g_toks)
    return (2 * prec * rec) / (prec + rec)


def drqa_exact_match(prediction: str, ground_truth: str) -> float:
    return 1.0 if normalize_answer(prediction) == normalize_answer(ground_truth) else 0.0


def substring_exact_match(prediction: str, ground_truth: str) -> float:
    ng = normalize_answer(ground_truth)
    return 1.0 if (ng and ng in normalize_answer(prediction)) else 0.0


def flatten_ground_truths(gt: Any) -> list[str]:
    if isinstance(gt, str):
        return [gt]
    if isinstance(gt, list):
        out: list[str] = []
        for x in gt:
            out.extend(flatten_ground_truths(x))
        return out
    return [str(gt)]


def parse_output_official(output_text: str, answer_prefix: str = "Answer:") -> str:
    for pat in (
        re.compile(rf"(?:{re.escape(answer_prefix)})(.*)(?:\n|$)", flags=re.IGNORECASE),
        re.compile(r"(?:^)(.*)(?:\n|$)"),
    ):
        m = pat.search(output_text or "")
        if m:
            extracted = m.group(1).strip()
            return re.sub(rf"^{re.escape(answer_prefix)}", "", extracted, flags=re.IGNORECASE).strip()
    return (output_text or "").strip()


def parse_icl_flexible(output_text: str) -> str:
    s = (output_text or "").strip()
    m = re.search(r"label\s*[:：]\s*([^\s,\.;]+)", s, flags=re.IGNORECASE)
    if m:
        return m.group(1).strip().strip('"\'`')
    m2 = re.search(r"(-?\d+)", s)
    if m2 and len(s) <= 40:
        return m2.group(1)
    return parse_output_official(s)


def parse_detective_flexible(output_text: str) -> str:
    s = (output_text or "").strip()
    # Try JSON extraction first (matches detective_qa's Output: {"answer": "...", "reasoning": "..."})
    for m in re.finditer(r"\{[^{}]*\"answer\"\s*:\s*\"([^\"]+)\"[^{}]*\}", s, flags=re.DOTALL):
        return m.group(1).strip()
    m_ans = re.search(r'"answer"\s*:\s*"([^"]+)"', s)
    if m_ans:
        return m_ans.group(1).strip()
    m_opt = re.search(r"\b([A-D])\.\s*([^\n\"\}]+)", s)
    if m_opt:
        return f"{m_opt.group(1)}. {m_opt.group(2).strip()}"
    return parse_output_official(s)


def _extract_last_json_obj(text: str) -> dict[str, Any] | None:
    if not text:
        return None
    fenced = re.findall(r"```json\s*(\{.*?\})\s*```", text, flags=re.DOTALL | re.IGNORECASE)
    for cand in reversed(fenced):
        try:
            obj = json.loads(cand)
            if isinstance(obj, dict):
                return obj
        except Exception:
            pass
    matches = re.findall(r"\{[^{}]*\}", text, flags=re.DOTALL)
    for cand in reversed(matches):
        try:
            obj = json.loads(cand)
            if isinstance(obj, dict):
                return obj
        except Exception:
            pass
    return None


# Recsys movie matching (fast rapidfuzz Levenshtein matching official eval_other_utils.py)
_RECSYS_CACHE: dict[str, Any] = {}


def _get_recsys_maps() -> tuple[dict[int, str], list[str], list[str]]:
    if "id_to_name" not in _RECSYS_CACHE:
        raw = json.loads((DATA_DIR / "entity2id.json").read_text(encoding="utf-8"))
        id_to_name: dict[int, str] = {}
        for name, eid in raw.items():
            fn = str(name).split("/")[-1].replace("_", " ").replace("-", " ").replace(">", " ")
            fn = re.sub(r"\([^()]*\)", "", fn)
            fn = re.sub(r"\s+", " ", fn).strip()
            id_to_name[int(eid)] = fn
        unique_cands = list(set(id_to_name.values()))
        unique_lower = [c.lower() for c in unique_cands]
        _RECSYS_CACHE["id_to_name"] = id_to_name
        _RECSYS_CACHE["cands"] = unique_cands
        _RECSYS_CACHE["cands_lower"] = unique_lower
    return _RECSYS_CACHE["id_to_name"], _RECSYS_CACHE["cands"], _RECSYS_CACHE["cands_lower"]


def score_recsys(prediction: str, answer: Any) -> dict[str, float]:
    from rapidfuzz.distance import Levenshtein

    id_to_name, cands, cands_lower = _get_recsys_maps()
    txt = prediction or ""
    if "1." in txt:
        _, rec_text = txt.split("1.", maxsplit=1)
    else:
        rec_text = txt.replace(",", "\n")
    raw_items: list[str] = []
    for line in rec_text.split("\n"):
        cleaned = re.sub(r"\([^()]*\)", "", line.strip())
        cleaned = re.sub(r"^(?:\d+[\.\)、]?\s*[\-\—\–]?\s*)?", "", cleaned)
        cleaned = re.sub(r"\s+", " ", cleaned).strip()
        if cleaned:
            raw_items.append(cleaned)
    raw_items = raw_items[:20]

    predicted_movies: list[str] = []
    for item in raw_items:
        low = item.lower()
        best_idx = 0
        best_d = 10**9
        for i, cl in enumerate(cands_lower):
            d = Levenshtein.distance(low, cl)
            if d < best_d:
                best_d = d
                best_idx = i
                if d == 0:
                    break
        predicted_movies.append(cands[best_idx])

    gt_ids = [int(x.strip()) for x in flatten_ground_truths(answer) if str(x).strip().isdigit()]
    gt_movies = [id_to_name[i] for i in gt_ids if i in id_to_name]
    if not gt_movies:
        return {"recsys_recall@1": 0.0, "recsys_recall@5": 0.0, "recsys_recall@10": 0.0}
    r1 = sum(m in predicted_movies[:1] for m in gt_movies) / len(gt_movies)
    r5 = sum(m in predicted_movies[:5] for m in gt_movies) / len(gt_movies)
    r10 = sum(m in predicted_movies[:10] for m in gt_movies) / len(gt_movies)
    return {"recsys_recall@1": r1, "recsys_recall@5": r5, "recsys_recall@10": r10}


# ---------------------------------------------------------------------------
# Token-Based Chunking & Tail Truncation (matching official ConversationCreator)
# ---------------------------------------------------------------------------

def _get_tokenizer():
    import tiktoken

    return tiktoken.get_encoding("o200k_base")


def chunk_context_tokens(text: str, chunk_size: int = 4096, max_total_tokens: int | None = None) -> tuple[list[str], int, bool]:
    """Chunk text into ~chunk_size token pieces; if max_total_tokens is set, keep tail (official rule)."""
    enc = _get_tokenizer()
    toks = enc.encode(text, disallowed_special=())
    orig_tokens = len(toks)
    truncated = False
    if max_total_tokens is not None and len(toks) > max_total_tokens:
        toks = toks[-max_total_tokens:]
        truncated = True
    chunks: list[str] = []
    for start in range(0, len(toks), chunk_size):
        piece = enc.decode(toks[start : start + chunk_size]).strip()
        if piece:
            chunks.append(piece)
    return chunks, orig_tokens, truncated


def build_memorize_prefix_messages(
    chunks: list[str],
    template_key: str,
    templates_bundle: dict[str, Any],
    api: str,
    provider: str,
    model: str,
) -> list[dict[str, Any]]:
    """Build deterministic multi-turn `<User> chunk_i` / `<Assistant> ack` transcript for KV cache reuse."""
    mem_tmpl = templates_bundle["BASE_TEMPLATES"][template_key]["memorize"]
    msgs: list[dict[str, Any]] = []
    base_ts = 1_767_225_600_000  # deterministic 2026-01-01T00:00:00Z
    for idx, ch in enumerate(chunks):
        rendered = mem_tmpl.format(
            context=ch,
            **({"time_stamp": STATIC_MEMORIZE_TS} if "{time_stamp}" in mem_tmpl else {}),
        )
        if "<Assistant>" in rendered:
            u_part, a_part = rendered.split("<Assistant>", maxsplit=1)
            u_text = u_part.strip()
            a_text = a_part.strip()
        else:
            u_text = rendered.strip()
            a_text = "I have memorized this chunk and am ready for the next chunk or question."
        msgs.append({"role": "user", "content": u_text, "timestamp": base_ts + idx * 2000})
        msgs.append(
            {
                "role": "assistant",
                "content": [{"type": "text", "text": a_text}],
                "api": api,
                "provider": provider,
                "model": model,
                "usage": {
                    "input": 0,
                    "output": 0,
                    "cacheRead": 0,
                    "cacheWrite": 0,
                    "totalTokens": 0,
                    "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0},
                },
                "stopReason": "stop",
                "timestamp": base_ts + idx * 2000 + 1000,
            }
        )
    return msgs


def extract_text_from_complete(resp: dict[str, Any]) -> str:
    parts: list[str] = []
    for blk in resp.get("content") or []:
        if isinstance(blk, dict) and blk.get("type") == "text":
            parts.append(str(blk.get("text") or ""))
    return "".join(parts).strip()


# ---------------------------------------------------------------------------
# LLM-as-Judge Helpers (LongMemEval & InfBench-Sum, routed via pi-server)
# ---------------------------------------------------------------------------

def judge_longmemeval(
    judge_client: PiServerClient,
    qtype: str,
    qid: str,
    question: str,
    answer: Any,
    prediction: str,
) -> tuple[float, dict[str, Any]]:
    gt_str = ", ".join(flatten_ground_truths(answer))
    prompt = get_longmemeval_judge_prompt(
        task=qtype or "multi-session",
        question=question,
        answer=gt_str,
        response=prediction,
        abstention="_abs" in (qid or ""),
    )
    resp = judge_client.complete(
        messages=[{"role": "user", "content": prompt, "timestamp": now_millis()}],
        temperature=0.0,
        max_tokens=32,
    )
    txt = extract_text_from_complete(resp)
    label = 1.0 if "yes" in txt.lower() else 0.0
    usage = resp.get("usage") or {}
    return label, {
        "judge_text": txt[:80],
        "judge_tokens": int(usage.get("totalTokens") or 0),
        "judge_cost": float((usage.get("cost") or {}).get("total") or 0.0),
    }


def judge_infbench_sum(
    judge_client: PiServerClient,
    sum_prompts: dict[str, str],
    keypoints: list[str],
    expert_summary: str,
    prediction: str,
) -> tuple[float, dict[str, Any]]:
    pred_clean = (prediction or "").strip()
    if not pred_clean:
        return 0.0, {"fluency": 0, "recall": 0.0, "precision": 0.0, "f1": 0.0, "judge_tokens": 0, "judge_cost": 0.0}

    kp_text = "\n".join(f"{i+1}. {kp}" for i, kp in enumerate(keypoints))
    fp = sum_prompts["fluency_prompt_book"].format(text=pred_clean)
    rp = sum_prompts["recall_prompt_book"].format(keypoints=kp_text, summary=pred_clean)
    pp = sum_prompts["precision_prompt_book"].format(expert_summary=expert_summary, summary=pred_clean)

    j_toks = 0
    j_cost = 0.0
    parsed_objs: list[dict[str, Any] | None] = []
    for p_txt, mtok in ((fp, 256), (rp, 2048), (pp, 2048)):
        resp = judge_client.complete(
            messages=[{"role": "user", "content": p_txt, "timestamp": now_millis()}],
            temperature=0.1,
            max_tokens=mtok,
        )
        u = resp.get("usage") or {}
        j_toks += int(u.get("totalTokens") or 0)
        j_cost += float((u.get("cost") or {}).get("total") or 0.0)
        parsed_objs.append(_extract_last_json_obj(extract_text_from_complete(resp)))

    f_obj, r_obj, p_obj = parsed_objs
    flu = float((f_obj or {}).get("fluency", 0))
    rec_found = float((r_obj or {}).get("recall", 0))
    prec_found = float((p_obj or {}).get("precision", 0))
    sent_cnt = float((p_obj or {}).get("sentence_count", 0))

    rec = min(1.0, rec_found / len(keypoints)) if keypoints else 0.0
    prec = min(1.0, prec_found / sent_cnt) if sent_cnt > 0 else 0.0
    f1 = flu * 2.0 * (rec * prec) / (rec + prec) if (rec + prec) > 0 else 0.0
    return f1, {
        "fluency": flu,
        "recall": round(rec, 4),
        "precision": round(prec, 4),
        "f1": round(f1, 4),
        "judge_tokens": j_toks,
        "judge_cost": round(j_cost, 6),
    }


# ---------------------------------------------------------------------------
# Score One Prediction
# ---------------------------------------------------------------------------

def score_prediction(
    spec: dict[str, Any],
    prediction: str,
    question: str,
    answer: Any,
    qtype: str | None,
    qid: str | None,
    keypoints: list[str] | None,
    judge_client: PiServerClient | None,
    sum_prompts: dict[str, str],
) -> dict[str, Any]:
    metric_kind = spec["metric"]
    gts = flatten_ground_truths(answer)
    parsed_off = parse_output_official(prediction)

    if metric_kind == "substring_exact_match":
        raw_sub = max(
            max(substring_exact_match(prediction, g) for g in gts),
            max(substring_exact_match(parsed_off, g) for g in gts),
        )
        raw_em = max(
            max(drqa_exact_match(prediction, g) for g in gts),
            max(drqa_exact_match(parsed_off, g) for g in gts),
        )
        f1 = max(
            max(f1_score(prediction, g) for g in gts),
            max(f1_score(parsed_off, g) for g in gts),
        )
        out: dict[str, Any] = {
            "raw_official_score": raw_sub,
            "parsed_score": raw_sub,
            "exact_match": raw_em,
            "f1": round(f1, 4),
        }
        if spec["template"] == "eventqa":
            ev_rec = 1.0 if all(g.lower() in (prediction or "").lower() for g in gts) else 0.0
            out["eventqa_recall"] = ev_rec
        return out

    if metric_kind == "exact_match":
        raw_em = max(drqa_exact_match(parsed_off, g) for g in gts)
        if spec["template"] == "in_context_learning":
            flex = parse_icl_flexible(prediction)
            parsed_em = max(raw_em, max(drqa_exact_match(flex, g) for g in gts))
        elif spec["template"] == "detective_qa":
            flex = parse_detective_flexible(prediction)
            parsed_em = max(raw_em, max(drqa_exact_match(flex, g) for g in gts))
            # Also match choice letter if GT is "C. ..." and flex is "C" or starts with "C."
            for g in gts:
                mg = re.match(r"^([A-D])\.\s*(.*)$", g.strip())
                if mg:
                    letter = mg.group(1).upper()
                    mflex = re.match(r"^([A-D])(?:\.|$|\s)", flex.strip(), flags=re.IGNORECASE)
                    if mflex and mflex.group(1).upper() == letter:
                        parsed_em = 1.0
        else:
            parsed_em = max(raw_em, max(drqa_exact_match(prediction, g) for g in gts))
        return {
            "raw_official_score": raw_em,
            "parsed_score": parsed_em,
            "f1": round(max(f1_score(parsed_off, g) for g in gts), 4),
        }

    if metric_kind == "recsys_recall@5":
        rs = score_recsys(prediction, answer)
        return {
            "raw_official_score": rs["recsys_recall@5"],
            "parsed_score": rs["recsys_recall@5"],
            **{k: round(v, 4) for k, v in rs.items()},
        }

    if metric_kind == "longmemeval_judge":
        assert judge_client is not None
        score, jmeta = judge_longmemeval(judge_client, qtype or "multi-session", qid or "", question, answer, prediction)
        return {"raw_official_score": score, "parsed_score": score, **jmeta}

    if metric_kind == "infbench_sum_judge":
        assert judge_client is not None
        score, jmeta = judge_infbench_sum(judge_client, sum_prompts, keypoints or [], gts[0] if gts else "", prediction)
        return {"raw_official_score": score, "parsed_score": score, **jmeta}

    raise ValueError(f"Unknown metric kind: {metric_kind}")


# ---------------------------------------------------------------------------
# Mode 1: Long-Context Multi-Turn Evaluation via `pi-server` `POST /complete`
# ---------------------------------------------------------------------------

def _load_split_rows(split_name: str, source_filter: str) -> list[dict[str, Any]]:
    import polars as pl

    pq = DATA_DIR / f"{split_name}-00000-of-00001.parquet"
    df = pl.read_parquet(pq)
    out: list[dict[str, Any]] = []
    for row in df.to_dicts():
        meta = row.get("metadata") or {}
        if isinstance(meta, dict) and meta.get("source") == source_filter:
            out.append(row)
    return out


def _select_queries_across_samples(rows: list[dict[str, Any]], max_q: int) -> list[tuple[int, list[int]]]:
    """Deterministically distribute up to `max_q` queries evenly across available context samples."""
    if not rows:
        return []
    n_samples = len(rows)
    if max_q <= 0:
        return [(i, list(range(len(r["questions"])))) for i, r in enumerate(rows)]
    base_per = max(1, max_q // n_samples)
    rem = max(0, max_q - base_per * n_samples) if max_q >= n_samples else 0
    plan: list[tuple[int, list[int]]] = []
    used = 0
    for i, r in enumerate(rows):
        if used >= max_q:
            break
        want = min(len(r["questions"]), base_per + (1 if i < rem else 0), max_q - used)
        if want > 0:
            plan.append((i, list(range(want))))
            used += want
    return plan


def run_long_context_mode(
    model: str = "deepseek-flash",
    judge_model: str = "deepseek-chat",
    concurrency: int = 6,
    max_queries_override: int | None = None,
    max_context_tokens: int = 260_000,
    chunk_size: int = 4096,
    competencies: list[str] | None = None,
    smoke: bool = False,
) -> dict[str, Any]:
    templates_bundle = _load_official_templates()
    sum_prompts = _load_sum_prompts()
    selected_comps = competencies or list(COMPETENCY_SUBDATASETS.keys())

    started = time.perf_counter()
    comp_results: dict[str, Any] = {}
    totals = {
        "queries": 0,
        "errors": 0,
        "input_tokens": 0,
        "cached_tokens": 0,
        "output_tokens": 0,
        "total_tokens": 0,
        "cost_usd": 0.0,
        "judge_tokens": 0,
        "judge_cost_usd": 0.0,
    }

    with PiServerClient(model=model, tools_mode="none") as client, PiServerClient(
        model=judge_model, tools_mode="none"
    ) as judge_client:
        health = dict(client.health)
        print(
            f"[mab-lc] pi-server /health: model={health.get('model')}, api={health.get('api')}, "
            f"window={health.get('context_window')}, thinking={health.get('thinking_level')} | "
            f"judge={judge_client.health.get('model')}",
            flush=True,
        )

        for comp in selected_comps:
            specs = COMPETENCY_SUBDATASETS[comp]
            sub_reports: dict[str, Any] = {}
            for spec in specs:
                src = spec["source"]
                max_q = 1 if smoke else (max_queries_override if max_queries_override is not None else spec["default_max_q"])
                rows = _load_split_rows(comp, src)
                plan = _select_queries_across_samples(rows, max_q)
                sys_prompt = templates_bundle["SYSTEM_MESSAGE"]
                q_tmpl = templates_bundle["BASE_TEMPLATES"][spec["template"]]["query"]["long_context_agent"]

                print(
                    f"[mab-lc] >>> {comp} :: {src} ({spec['label']}) — "
                    f"{len(plan)} context(s), {sum(len(qs) for _, qs in plan)} queries ...",
                    flush=True,
                )
                sub_items: list[dict[str, Any]] = []
                sub_in = sub_cr = sub_out = sub_tok = sub_errs = sub_jtok = 0
                sub_cost = sub_jcost = 0.0
                t_sub = time.perf_counter()

                for sample_idx, q_indices in plan:
                    row = rows[sample_idx]
                    meta = row.get("metadata") or {}
                    cur_budget = max_context_tokens
                    chunks, orig_toks, was_trunc = chunk_context_tokens(
                        str(row["context"]), chunk_size=chunk_size, max_total_tokens=cur_budget
                    )
                    prefix_msgs = build_memorize_prefix_messages(
                        chunks, spec["template"], templates_bundle, client.api, client.provider, client.model
                    )

                    def _exec_one(qi: int, pfx: list[dict[str, Any]], budget_tok: int) -> dict[str, Any]:
                        q_raw = str(row["questions"][qi])
                        ans = row["answers"][qi]
                        q_types = meta.get("question_types") or []
                        q_ids = meta.get("question_ids") or []
                        qtype = q_types[qi] if qi < len(q_types) else None
                        qid = q_ids[qi] if qi < len(q_ids) else f"{src}_s{sample_idx}_q{qi}"
                        kps = meta.get("keypoints") or []
                        q_msg = q_tmpl.format(question=q_raw)
                        max_out = 4096 if spec["template"] in ("infbench_sum", "detective_qa", "recsys_redial") else 2048

                        # Overflow/length-safe retry with 20% tighter tail budget if DeepSeek tokenizer > tiktoken
                        local_pfx = pfx
                        local_budget = budget_tok
                        resp: dict[str, Any] = {}
                        for _ov_try in range(3):
                            msgs = local_pfx + [{"role": "user", "content": q_msg, "timestamp": 1_767_225_600_000 + len(local_pfx) * 2000}]
                            resp = client.complete(
                                messages=msgs,
                                system_prompt=sys_prompt,
                                tools=None,
                                temperature=0.0,
                                max_tokens=max_out,
                            )
                            err_s = str(resp.get("errorMessage") or "")
                            if "402" in err_s or "insufficient balance" in err_s.lower() or "billing_error" in err_s.lower():
                                break
                            pred_try = extract_text_from_complete(resp)
                            hit_empty_len = resp.get("stopReason") == "length" and not pred_try
                            hit_ctx_err = resp.get("stopReason") == "error" and (
                                "context" in err_s.lower() or "maximum" in err_s.lower() or "token" in err_s.lower() or "400" in err_s
                            )
                            if hit_empty_len or hit_ctx_err:
                                local_budget = int(local_budget * 0.80)
                                c2, _, _ = chunk_context_tokens(str(row["context"]), chunk_size=chunk_size, max_total_tokens=local_budget)
                                local_pfx = build_memorize_prefix_messages(
                                    c2, spec["template"], templates_bundle, client.api, client.provider, client.model
                                )
                                continue
                            break

                        is_err = resp.get("stopReason") == "error" or (resp.get("stopReason") == "length" and not extract_text_from_complete(resp))
                        pred = "" if is_err else extract_text_from_complete(resp)
                        u = resp.get("usage") or {}
                        sc = (
                            {"raw_official_score": 0.0, "parsed_score": 0.0, "error": resp.get("errorMessage")}
                            if is_err
                            else score_prediction(
                                spec, pred, q_raw, ans, qtype, qid, kps, judge_client, sum_prompts
                            )
                        )
                        return {
                            "sample_idx": sample_idx,
                            "q_idx": qi,
                            "qid": qid,
                            "orig_ctx_tokens": orig_toks,
                            "truncated": was_trunc,
                            "is_error": is_err,
                            "prediction_preview": pred[:160],
                            "input_tokens": int(u.get("input") or 0),
                            "cached_tokens": int(u.get("cacheRead") or 0),
                            "output_tokens": int(u.get("output") or 0),
                            "total_tokens": int(u.get("totalTokens") or 0),
                            "cost_usd": float((u.get("cost") or {}).get("total") or 0.0),
                            **sc,
                        }

                    # Warmup Query 0 synchronously so Queries 1..N hit warm 3-breakpoint KV cache!
                    first_res = _exec_one(q_indices[0], prefix_msgs, cur_budget)
                    sub_items.append(first_res)

                    rest = q_indices[1:]
                    if rest:
                        with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, concurrency)) as pool:
                            futs = [pool.submit(_exec_one, qi, prefix_msgs, cur_budget) for qi in rest]
                            for fut in concurrent.futures.as_completed(futs):
                                sub_items.append(fut.result())

                for it in sub_items:
                    sub_in += it["input_tokens"]
                    sub_cr += it["cached_tokens"]
                    sub_out += it["output_tokens"]
                    sub_tok += it["total_tokens"]
                    sub_cost += it["cost_usd"]
                    sub_jtok += int(it.get("judge_tokens") or 0)
                    sub_jcost += float(it.get("judge_cost") or 0.0)
                    if it["is_error"]:
                        sub_errs += 1

                n = len(sub_items)
                raw_pct = (100.0 * sum(it["raw_official_score"] for it in sub_items) / n) if n else 0.0
                parsed_pct = (100.0 * sum(it["parsed_score"] for it in sub_items) / n) if n else 0.0
                kv_pct = (100.0 * sub_cr / (sub_in + sub_cr)) if (sub_in + sub_cr) > 0 else 0.0
                dur_s = round(time.perf_counter() - t_sub, 2)

                sub_reports[src] = {
                    "label": spec["label"],
                    "metric": spec["metric"],
                    "group": spec.get("group"),
                    "samples_evaluated": len(plan),
                    "queries_evaluated": n,
                    "raw_official_pct": round(raw_pct, 2),
                    "parsed_pct": round(parsed_pct, 2),
                    "errors": sub_errs,
                    "input_tokens": sub_in,
                    "cached_tokens": sub_cr,
                    "output_tokens": sub_out,
                    "total_tokens": sub_tok,
                    "kv_cache_hit_pct": round(kv_pct, 2),
                    "cost_usd": round(sub_cost, 6),
                    "judge_tokens": sub_jtok,
                    "judge_cost_usd": round(sub_jcost, 6),
                    "duration_s": dur_s,
                }
                print(
                    f"[mab-lc] <<< {spec['label']:<14} raw={raw_pct:5.1f}%  parsed={parsed_pct:5.1f}%  "
                    f"n={n:>2}  err={sub_errs}  kv={kv_pct:5.1f}%  cost=${sub_cost:.4f}  dur={dur_s:.1f}s",
                    flush=True,
                )

                totals["queries"] += n
                totals["errors"] += sub_errs
                totals["input_tokens"] += sub_in
                totals["cached_tokens"] += sub_cr
                totals["output_tokens"] += sub_out
                totals["total_tokens"] += sub_tok
                totals["cost_usd"] += sub_cost
                totals["judge_tokens"] += sub_jtok
                totals["judge_cost_usd"] += sub_jcost

            # Compute competency average following exact Table 3 aggregation:
            # For Test_Time_Learning: average(MCC_avg, Recom@5) where MCC_avg = mean of 5 ICL tasks.
            if comp == "Test_Time_Learning":
                mcc_raw = [v["raw_official_pct"] for v in sub_reports.values() if v.get("group") == "MCC"]
                mcc_parsed = [v["parsed_pct"] for v in sub_reports.values() if v.get("group") == "MCC"]
                rec_raw = [v["raw_official_pct"] for v in sub_reports.values() if v.get("group") != "MCC"]
                rec_parsed = [v["parsed_pct"] for v in sub_reports.values() if v.get("group") != "MCC"]
                parts_raw = ([sum(mcc_raw) / len(mcc_raw)] if mcc_raw else []) + rec_raw
                parts_parsed = ([sum(mcc_parsed) / len(mcc_parsed)] if mcc_parsed else []) + rec_parsed
                comp_raw = sum(parts_raw) / len(parts_raw) if parts_raw else 0.0
                comp_parsed = sum(parts_parsed) / len(parts_parsed) if parts_parsed else 0.0
                comp_results[comp] = {
                    "raw_official_avg_pct": round(comp_raw, 2),
                    "parsed_avg_pct": round(comp_parsed, 2),
                    "mcc_raw_avg_pct": round(sum(mcc_raw) / len(mcc_raw), 2) if mcc_raw else None,
                    "mcc_parsed_avg_pct": round(sum(mcc_parsed) / len(mcc_parsed), 2) if mcc_parsed else None,
                    "subdatasets": sub_reports,
                }
            else:
                vals_raw = [v["raw_official_pct"] for v in sub_reports.values()]
                vals_parsed = [v["parsed_pct"] for v in sub_reports.values()]
                comp_results[comp] = {
                    "raw_official_avg_pct": round(sum(vals_raw) / len(vals_raw), 2) if vals_raw else 0.0,
                    "parsed_avg_pct": round(sum(vals_parsed) / len(vals_parsed), 2) if vals_parsed else 0.0,
                    "subdatasets": sub_reports,
                }

    overall_raw = (
        sum(c["raw_official_avg_pct"] for c in comp_results.values()) / len(comp_results) if comp_results else 0.0
    )
    overall_parsed = (
        sum(c["parsed_avg_pct"] for c in comp_results.values()) / len(comp_results) if comp_results else 0.0
    )
    kv_overall = (
        100.0 * totals["cached_tokens"] / (totals["input_tokens"] + totals["cached_tokens"])
        if (totals["input_tokens"] + totals["cached_tokens"]) > 0
        else 0.0
    )

    return {
        "mode": "long_context",
        "model": health.get("model") or model,
        "api": health.get("api"),
        "thinking_level": health.get("thinking_level"),
        "context_window": health.get("context_window"),
        "max_context_tokens_budget": max_context_tokens,
        "chunk_size": chunk_size,
        "judge_model": judge_model,
        "overall_raw_official_pct": round(overall_raw, 2),
        "overall_parsed_pct": round(overall_parsed, 2),
        "kv_cache_hit_pct": round(kv_overall, 2),
        "totals": {
            **totals,
            "cost_usd": round(totals["cost_usd"], 6),
            "judge_cost_usd": round(totals["judge_cost_usd"], 6),
        },
        "wall_s": round(time.perf_counter() - started, 2),
        "competencies": comp_results,
    }


# ---------------------------------------------------------------------------
# Stateful `pi-server.exe` SSE Helper (shared by Mode 2 Agentic & Mode 3 Probe)
# ---------------------------------------------------------------------------

def _http_json(base_url: str, method: str, path: str, body: dict[str, Any] | None = None, timeout: float = 60.0) -> tuple[int, Any]:
    data = json.dumps(body, ensure_ascii=False).encode("utf-8") if body is not None else None
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(f"{base_url}{path}", data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            raw = r.read().decode("utf-8", errors="replace")
            return r.status, (json.loads(raw) if raw.strip() else {})
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", errors="replace")
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, {"raw": raw}


def _start_pi_server(
    cwd_dir: Path,
    sessions_dir: Path,
    tools_mode: str = "read_only",
    enable_memory: bool = True,
    model: str = "deepseek-flash",
    thinking_level: str | None = None,
) -> tuple[subprocess.Popen[bytes], str, int, dict[str, Any]]:
    api_key = resolve_deepseek_api_key()
    if not api_key:
        raise RuntimeError("DEEPSEEK_API_KEY not found")
    port = pick_free_port()
    base_url = f"http://127.0.0.1:{port}"
    cmd = [
        str(DEFAULT_SERVER_BIN),
        "--host", "127.0.0.1",
        "--port", str(port),
        "--cwd", str(cwd_dir),
        "--sessions-dir", str(sessions_dir),
        "--tools", tools_mode,
        "--provider", "deepseek",
        "--model", model,
    ]
    if enable_memory:
        cmd.append("--memory")
    if thinking_level:
        cmd.extend(["--thinking", thinking_level])

    env = os.environ.copy()
    env["DEEPSEEK_API_KEY"] = api_key
    proc = subprocess.Popen(cmd, cwd=str(cwd_dir), env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    deadline = time.monotonic() + 20.0
    health: dict[str, Any] = {}
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            err = proc.stderr.read().decode("utf-8", "replace") if proc.stderr else ""
            raise RuntimeError(f"pi-server exited prematurely ({proc.returncode}): {err}")
        try:
            code, h = _http_json(base_url, "GET", "/health", timeout=2.0)
            if code == 200 and isinstance(h, dict) and h.get("status") == "ok":
                health = h
                break
        except Exception:
            pass
        time.sleep(0.1)
    if not health:
        proc.kill()
        raise RuntimeError("Timed out waiting for pi-server /health")
    return proc, base_url, port, health


def _stop_pi_server(proc: subprocess.Popen[bytes] | None) -> None:
    if proc is None:
        return
    if proc.poll() is None:
        try:
            proc.terminate()
            proc.wait(timeout=4.0)
        except Exception:
            try:
                proc.kill()
                proc.wait(timeout=3.0)
            except Exception:
                pass
    for s in (proc.stdout, proc.stderr):
        if s is not None:
            try:
                s.close()
            except Exception:
                pass


def _sse_prompt(port: int, sid: str, message: str, timeout: float = 240.0) -> dict[str, Any]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    conn.request(
        "POST",
        f"/sessions/{sid}/prompt",
        body=json.dumps({"message": message}, ensure_ascii=False).encode("utf-8"),
        headers={"Content-Type": "application/json", "Accept": "text/event-stream"},
    )
    resp = conn.getresponse()
    if resp.status != 200:
        err_body = resp.read().decode("utf-8", "replace")
        conn.close()
        raise RuntimeError(f"POST /sessions/{sid}/prompt HTTP {resp.status}: {err_body}")

    turns = 0
    tool_calls: list[str] = []
    final_reply = ""
    u_in = u_cr = u_out = u_tot = 0
    cost = 0.0
    errors: list[str] = []

    try:
        ev_name: str | None = None
        data_lines: list[str] = []
        while True:
            raw = resp.readline()
            if not raw:
                break
            line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
            if line == "":
                if data_lines:
                    payload = "\n".join(data_lines)
                    data_lines = []
                    try:
                        obj = json.loads(payload)
                    except Exception:
                        continue
                    etype = obj.get("type") or ev_name
                    if etype == "tool_execution_start":
                        tool_calls.append(str(obj.get("toolName") or obj.get("tool_name") or ""))
                    elif etype == "turn_end":
                        turns += 1
                        msg = obj.get("message") or {}
                        u = msg.get("usage") or {}
                        u_in += int(u.get("input") or 0)
                        u_cr += int(u.get("cacheRead") or 0)
                        u_out += int(u.get("output") or 0)
                        u_tot += int(u.get("totalTokens") or 0)
                        cost += float((u.get("cost") or {}).get("total") or 0.0)
                        parts = [
                            str(c.get("text") or "")
                            for c in (msg.get("content") or [])
                            if isinstance(c, dict) and c.get("type") == "text"
                        ]
                        if parts:
                            final_reply = "".join(parts).strip()
                    elif etype == "error":
                        errors.append(str(obj.get("message") or obj))
                    elif etype == "agent_end":
                        break
                ev_name = None
                continue
            if line.startswith(":"):
                continue
            if line.startswith("event:"):
                ev_name = line[6:].strip()
            elif line.startswith("data:"):
                data_lines.append(line[5:].lstrip(" "))
    finally:
        conn.close()

    return {
        "turns": turns,
        "tool_calls": tool_calls,
        "final_reply": final_reply,
        "input_tokens": u_in,
        "cached_tokens": u_cr,
        "output_tokens": u_out,
        "total_tokens": u_tot,
        "cost_usd": round(cost, 6),
        "errors": errors,
    }


# ---------------------------------------------------------------------------
# Mode 2: Stateful Agentic Session + Episodic Workspace Chunks (Zero Truncation)
# ---------------------------------------------------------------------------

def run_agentic_mode(
    model: str = "deepseek-flash",
    smoke: bool = False,
) -> dict[str, Any]:
    templates_bundle = _load_official_templates()
    sum_prompts = _load_sum_prompts()
    started = time.perf_counter()

    slice_specs = AGENTIC_SLICE_SPECS[:2] if smoke else AGENTIC_SLICE_SPECS
    spec_lookup = {s["source"]: s for specs in COMPETENCY_SUBDATASETS.values() for s in specs}

    sub_reports: dict[str, Any] = {}
    totals = {"queries": 0, "errors": 0, "turns": 0, "tools": 0, "input_tokens": 0, "cached_tokens": 0, "output_tokens": 0, "total_tokens": 0, "cost_usd": 0.0}

    for comp, src, n_q in slice_specs:
        q_count = 1 if smoke else n_q
        spec = spec_lookup[src]
        rows = _load_split_rows(comp, src)
        row = rows[0]
        # Full UNTRUNCATED episodic chunks!
        chunks, orig_toks, _ = chunk_context_tokens(str(row["context"]), chunk_size=4096, max_total_tokens=None)

        tmp_root = Path(tempfile.mkdtemp(prefix=f"xgbot-mab-ag-"))
        ws_dir = tmp_root / "workspace"
        sess_dir = tmp_root / "sessions"
        ep_dir = ws_dir / "episodic"
        ep_dir.mkdir(parents=True, exist_ok=True)
        sess_dir.mkdir(parents=True, exist_ok=True)

        for ci, ch in enumerate(chunks, 1):
            (ep_dir / f"chunk_{ci:04d}.md").write_text(ch, encoding="utf-8")
        (ep_dir / "MANIFEST.md").write_text(
            f"# Episodic Memory Archive — {src}\n"
            f"- Total chronological chunks: {len(chunks)} (`episodic/chunk_0001.md` .. `episodic/chunk_{len(chunks):04d}.md`)\n"
            f"- Higher chunk numbers are LATER in time (for conflict resolution, larger serial/later chunk supersedes earlier facts).\n"
            f"- Use `grep` to search across `episodic/` and `read` with `offset`/`limit` to verify exact facts.\n",
            encoding="utf-8",
        )

        proc: subprocess.Popen[bytes] | None = None
        items: list[dict[str, Any]] = []
        t_sub = time.perf_counter()
        try:
            proc, base_url, port, _health = _start_pi_server(
                ws_dir, sess_dir, tools_mode="read_only", enable_memory=True, model=model
            )
            q_tmpl = templates_bundle["BASE_TEMPLATES"][spec["template"]]["query"]["agentic_memory_agent"]
            sys_prompt = (
                "You are an autonomous memory-augmented agent. All incremental episodic memory chunks are stored "
                "chronologically in `episodic/chunk_0001.md` through `episodic/chunk_"
                f"{len(chunks):04d}.md` (see `episodic/MANIFEST.md`). Use `grep` and `read` efficiently to locate "
                "all relevant evidence (including later conflicting updates with higher serial numbers) before answering "
                "concisely in the exact requested format."
            )
            for qi in range(min(q_count, len(row["questions"]))):
                code, sess = _http_json(base_url, "POST", "/sessions", {"name": f"{src}-q{qi}", "system_prompt": sys_prompt})
                assert code in (200, 201), f"create_session failed: {code} {sess}"
                sid = str(sess["id"])
                q_raw = str(row["questions"][qi])
                ans = row["answers"][qi]
                q_msg = q_tmpl.format(question=q_raw)
                res = _sse_prompt(port, sid, q_msg, timeout=240.0)
                _http_json(base_url, "DELETE", f"/sessions/{sid}")

                is_err = bool(res["errors"]) and not res["final_reply"]
                sc = (
                    {"raw_official_score": 0.0, "parsed_score": 0.0}
                    if is_err
                    else score_prediction(spec, res["final_reply"], q_raw, ans, None, f"{src}_q{qi}", None, None, sum_prompts)
                )
                items.append({
                    "q_idx": qi,
                    "turns": res["turns"],
                    "tools_count": len(res["tool_calls"]),
                    "tools": res["tool_calls"][:12],
                    "prediction_preview": res["final_reply"][:160],
                    "is_error": is_err,
                    "input_tokens": res["input_tokens"],
                    "cached_tokens": res["cached_tokens"],
                    "output_tokens": res["output_tokens"],
                    "total_tokens": res["total_tokens"],
                    "cost_usd": res["cost_usd"],
                    **sc,
                })
        finally:
            _stop_pi_server(proc)
            shutil.rmtree(tmp_root, ignore_errors=True)

        n = len(items)
        raw_pct = 100.0 * sum(i["raw_official_score"] for i in items) / n if n else 0.0
        parsed_pct = 100.0 * sum(i["parsed_score"] for i in items) / n if n else 0.0
        s_in = sum(i["input_tokens"] for i in items)
        s_cr = sum(i["cached_tokens"] for i in items)
        s_out = sum(i["output_tokens"] for i in items)
        s_tok = sum(i["total_tokens"] for i in items)
        s_cost = sum(i["cost_usd"] for i in items)
        s_turns = sum(i["turns"] for i in items)
        s_tools = sum(i["tools_count"] for i in items)
        s_err = sum(1 for i in items if i["is_error"])
        kv = 100.0 * s_cr / (s_in + s_cr) if (s_in + s_cr) > 0 else 0.0

        sub_reports[src] = {
            "competency": comp,
            "label": spec["label"],
            "chunks_materialized": len(chunks),
            "orig_ctx_tokens": orig_toks,
            "queries_evaluated": n,
            "raw_official_pct": round(raw_pct, 2),
            "parsed_pct": round(parsed_pct, 2),
            "avg_turns": round(s_turns / n, 2) if n else 0.0,
            "avg_tools": round(s_tools / n, 2) if n else 0.0,
            "errors": s_err,
            "kv_cache_hit_pct": round(kv, 2),
            "cost_usd": round(s_cost, 6),
            "duration_s": round(time.perf_counter() - t_sub, 2),
        }
        print(
            f"[mab-ag] <<< {spec['label']:<14} chunks={len(chunks):>3} ({orig_toks:,} tok, 0 trunc)  "
            f"raw={raw_pct:5.1f}%  parsed={parsed_pct:5.1f}%  turns={s_turns}  tools={s_tools}  "
            f"kv={kv:5.1f}%  cost=${s_cost:.4f}",
            flush=True,
        )
        totals["queries"] += n
        totals["errors"] += s_err
        totals["turns"] += s_turns
        totals["tools"] += s_tools
        totals["input_tokens"] += s_in
        totals["cached_tokens"] += s_cr
        totals["output_tokens"] += s_out
        totals["total_tokens"] += s_tok
        totals["cost_usd"] += s_cost

    n_all = totals["queries"]
    all_raw = sum(v["raw_official_pct"] * v["queries_evaluated"] for v in sub_reports.values()) / n_all if n_all else 0.0
    all_parsed = sum(v["parsed_pct"] * v["queries_evaluated"] for v in sub_reports.values()) / n_all if n_all else 0.0
    kv_all = 100.0 * totals["cached_tokens"] / (totals["input_tokens"] + totals["cached_tokens"]) if (totals["input_tokens"] + totals["cached_tokens"]) > 0 else 0.0

    return {
        "mode": "agentic",
        "model": model,
        "overall_raw_official_pct": round(all_raw, 2),
        "overall_parsed_pct": round(all_parsed, 2),
        "kv_cache_hit_pct": round(kv_all, 2),
        "totals": {**totals, "cost_usd": round(totals["cost_usd"], 6)},
        "wall_s": round(time.perf_counter() - started, 2),
        "subdatasets": sub_reports,
    }


# ---------------------------------------------------------------------------
# Mode 3: Dedicated Live Probe of `crates/pi-server/src/memory.rs`
# ---------------------------------------------------------------------------

def run_workspace_memory_probe(model: str = "deepseek-flash") -> dict[str, Any]:
    """End-to-end live probe of `pi-server.exe --memory` across AR, CR, Selective Forgetting & Restart Persistence."""
    started = time.perf_counter()
    tmp_root = Path(tempfile.mkdtemp(prefix="xgbot-mem-probe-"))
    ws_dir = tmp_root / "workspace"
    sess_dir = tmp_root / "sessions"
    ws_dir.mkdir(parents=True, exist_ok=True)
    sess_dir.mkdir(parents=True, exist_ok=True)

    checks: list[dict[str, Any]] = []
    tot_tokens = 0
    tot_cost = 0.0
    proc: subprocess.Popen[bytes] | None = None

    def _rec(name: str, competency: str, ok: bool, detail: str) -> None:
        checks.append({"check": name, "competency": competency, "passed": ok, "detail": detail})
        print(f"[mab-mem] {'PASS' if ok else 'FAIL'} [{competency}] {name}: {detail}", flush=True)

    try:
        proc, base_url, port, _h = _start_pi_server(
            ws_dir, sess_dir, tools_mode="none", enable_memory=True, model=model
        )

        # 1. AR: Implicit ("我叫陈明") + Explicit ("记住 tax_rate = 6%") -> Cross-Session Retrieval
        _, s1 = _http_json(base_url, "POST", "/sessions", {"name": "mem-s1"})
        r1a = _sse_prompt(port, s1["id"], "我叫陈明")
        r1b = _sse_prompt(port, s1["id"], "记住 tax_rate = 6%")
        for r in (r1a, r1b):
            tot_tokens += r["total_tokens"]
            tot_cost += r["cost_usd"]
        code_m, mems = _http_json(base_url, "GET", "/memories")
        mem_map = {m["key"]: m for m in (mems if isinstance(mems, list) else [])}
        ok_store = (
            code_m == 200
            and mem_map.get("name", {}).get("value") == "陈明"
            and mem_map.get("name", {}).get("source") == "automatic"
            and mem_map.get("tax_rate", {}).get("value") == "6%"
            and mem_map.get("tax_rate", {}).get("source") == "explicit"
        )
        _rec("ar_implicit_and_explicit_store", "Accurate_Retrieval", ok_store, f"stored={list(mem_map.keys())}")

        # Cross-session recall (brand-new session S2 with empty chat history!)
        _, s2 = _http_json(base_url, "POST", "/sessions", {"name": "mem-s2"})
        r2a = _sse_prompt(port, s2["id"], "请问我叫什么名字？目前记住的 tax_rate 是多少？请简短直接回答。")
        tot_tokens += r2a["total_tokens"]
        tot_cost += r2a["cost_usd"]
        ok_recall = ("陈明" in r2a["final_reply"]) and ("6%" in r2a["final_reply"])
        _rec("ar_cross_session_recall", "Accurate_Retrieval", ok_recall, f"reply={r2a['final_reply'][:120]!r}")

        # 2. CR: Conflict Resolution via prompt ("更正 tax_rate = 9%") + Cross-session recall + PUT optimistic lock
        old_rev = int(mem_map.get("tax_rate", {}).get("revision", 0))
        r2b = _sse_prompt(port, s2["id"], "更正 tax_rate = 9%")
        tot_tokens += r2b["total_tokens"]
        tot_cost += r2b["cost_usd"]
        _, mems2 = _http_json(base_url, "GET", "/memories")
        mem_map2 = {m["key"]: m for m in (mems2 if isinstance(mems2, list) else [])}
        new_rev = int(mem_map2.get("tax_rate", {}).get("revision", 0))
        ok_cr_store = mem_map2.get("tax_rate", {}).get("value") == "9%" and new_rev > old_rev
        _rec("cr_prompt_correction_revision", "Conflict_Resolution", ok_cr_store, f"rev {old_rev}->{new_rev}, val={mem_map2.get('tax_rate', {}).get('value')}")

        _, s3 = _http_json(base_url, "POST", "/sessions", {"name": "mem-s3"})
        r3a = _sse_prompt(port, s3["id"], "请问当前的 tax_rate 是多少？只回答最新数值。")
        tot_tokens += r3a["total_tokens"]
        tot_cost += r3a["cost_usd"]
        ok_cr_recall = ("9%" in r3a["final_reply"]) and ("6%" not in r3a["final_reply"])
        _rec("cr_latest_value_wins_recall", "Conflict_Resolution", ok_cr_recall, f"reply={r3a['final_reply'][:120]!r}")

        # PUT /memories/tax_rate optimistic lock (stale -> 409, fresh -> 200)
        code_stale, _ = _http_json(base_url, "PUT", "/memories/tax_rate", {"revision": old_rev, "value": "99%"})
        code_put, put_res = _http_json(base_url, "PUT", "/memories/tax_rate", {"revision": new_rev, "value": "11%"})
        ok_put = code_stale == 409 and code_put == 200 and isinstance(put_res, dict) and put_res.get("value") == "11%"
        _rec("cr_put_optimistic_lock", "Conflict_Resolution", ok_put, f"stale={code_stale}, put={code_put}, val={(put_res or {}).get('value')}")

        # 3. Selective Forgetting: "别记住" suppression + "忘记 tax_rate" + zero leakage
        r3b = _sse_prompt(port, s3["id"], "别记住 temp_code = Z999")
        r3c = _sse_prompt(port, s3["id"], "忘记 tax_rate")
        for r in (r3b, r3c):
            tot_tokens += r["total_tokens"]
            tot_cost += r["cost_usd"]
        _, mems3 = _http_json(base_url, "GET", "/memories")
        keys3 = {m["key"] for m in (mems3 if isinstance(mems3, list) else [])}
        ok_forget_store = ("temp_code" not in keys3) and ("tax_rate" not in keys3)
        _rec("sf_dont_remember_and_forget_store", "Selective_Forgetting", ok_forget_store, f"remaining_keys={sorted(keys3)}")

        _, s4 = _http_json(base_url, "POST", "/sessions", {"name": "mem-s4"})
        r4a = _sse_prompt(port, s4["id"], "请问你保存的记忆里有 tax_rate 吗？如果没有请直接回答不知道。")
        tot_tokens += r4a["total_tokens"]
        tot_cost += r4a["cost_usd"]
        ok_no_leak = ("11%" not in r4a["final_reply"]) and ("9%" not in r4a["final_reply"]) and ("6%" not in r4a["final_reply"])
        _rec("sf_zero_leakage_after_forget", "Selective_Forgetting", ok_no_leak, f"reply={r4a['final_reply'][:120]!r}")

        # 4. Persistence across server restart + DELETE /memories/{key}
        r4b = _sse_prompt(port, s4["id"], "记住 project_codename = Orion-7")
        tot_tokens += r4b["total_tokens"]
        tot_cost += r4b["cost_usd"]
        _stop_pi_server(proc)
        proc = None
        time.sleep(0.3)

        # Restart fresh pi-server.exe on SAME cwd & sessions_dir!
        proc, base_url, port, _h2 = _start_pi_server(
            ws_dir, sess_dir, tools_mode="none", enable_memory=True, model=model
        )
        code_r, mems_after = _http_json(base_url, "GET", "/memories")
        map_after = {m["key"]: m for m in (mems_after if isinstance(mems_after, list) else [])}
        ok_persist_disk = (
            code_r == 200
            and map_after.get("project_codename", {}).get("value") == "Orion-7"
            and map_after.get("name", {}).get("value") == "陈明"
            and "tax_rate" not in map_after
        )
        _rec("persistence_across_restart_disk", "Persistence", ok_persist_disk, f"keys_after_restart={sorted(map_after.keys())}")

        _, s5 = _http_json(base_url, "POST", "/sessions", {"name": "mem-s5"})
        r5a = _sse_prompt(port, s5["id"], "重启后你记得的 project_codename 和我的名字分别是什么？")
        tot_tokens += r5a["total_tokens"]
        tot_cost += r5a["cost_usd"]
        ok_persist_recall = ("Orion-7" in r5a["final_reply"]) and ("陈明" in r5a["final_reply"])
        _rec("persistence_across_restart_recall", "Persistence", ok_persist_recall, f"reply={r5a['final_reply'][:120]!r}")

        # DELETE /memories/project_codename
        pc_rev = int(map_after.get("project_codename", {}).get("revision", 0))
        code_del, _ = _http_json(base_url, "DELETE", "/memories/project_codename", {"revision": pc_rev})
        _, mems_final = _http_json(base_url, "GET", "/memories")
        keys_final = {m["key"] for m in (mems_final if isinstance(mems_final, list) else [])}
        ok_del = code_del == 200 and "project_codename" not in keys_final
        _rec("sf_http_delete_memory", "Selective_Forgetting", ok_del, f"delete_http={code_del}, remaining={sorted(keys_final)}")
    finally:
        _stop_pi_server(proc)
        shutil.rmtree(tmp_root, ignore_errors=True)

    passed = sum(1 for c in checks if c["passed"])
    return {
        "mode": "workspace_memory_probe",
        "model": model,
        "passed": passed,
        "total": len(checks),
        "pass_rate_pct": round(100.0 * passed / len(checks), 2) if checks else 0.0,
        "tokens": tot_tokens,
        "cost_usd": round(tot_cost, 6),
        "wall_s": round(time.perf_counter() - started, 2),
        "checks": checks,
    }


def main() -> int:
    _maybe_reexec_in_venv()
    parser = argparse.ArgumentParser(description="Run Official MemoryAgentBench against Rust pi-server.exe")
    parser.add_argument("--mode", choices=["long_context", "agentic", "memory_probe", "all"], default="all")
    parser.add_argument("--model", default="deepseek-flash", help="Model ID (default: deepseek-flash)")
    parser.add_argument("--judge-model", default="deepseek-chat", help="Judge model for LongMemEval/InfSum (default: deepseek-chat)")
    parser.add_argument("--concurrency", type=int, default=6, help="Concurrent queries per warmed context (default: 6)")
    parser.add_argument("--max-queries-per-subdataset", type=int, default=None, help="Override per-subdataset query cap")
    parser.add_argument("--max-context-tokens", type=int, default=260000, help="Long-context tail truncation budget (default: 260000)")
    parser.add_argument("--smoke", action="store_true", help="1-query smoke validation per sub-dataset")
    parser.add_argument("--output", default=str(RESULTS_DIR / "memory_agent_bench.json"), help="Output JSON path")
    args = parser.parse_args()

    out_path = Path(args.output)
    report: dict[str, Any] = {
        "benchmark": "MemoryAgentBench-ICLR2026",
        "paper": "arXiv:2507.05257v4",
        "model": args.model,
        "judge_model": args.judge_model,
        "timestamp_ms": now_millis(),
    }

    if args.mode in ("memory_probe", "all"):
        report["workspace_memory_probe"] = run_workspace_memory_probe(model=args.model)

    if args.mode in ("long_context", "all"):
        report["long_context"] = run_long_context_mode(
            model=args.model,
            judge_model=args.judge_model,
            concurrency=args.concurrency,
            max_queries_override=args.max_queries_per_subdataset,
            max_context_tokens=args.max_context_tokens,
            smoke=args.smoke,
        )

    if args.mode in ("agentic", "all"):
        report["agentic"] = run_agentic_mode(model=args.model, smoke=args.smoke)

    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"\n[mab] Saved complete MemoryAgentBench report -> {out_path}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
