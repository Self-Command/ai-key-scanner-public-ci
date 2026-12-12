# akc-rules 冻结数据（0.3.0 / e2911a8）

本目录是 Rust 重写的规则事实源，冻结自 Python 产品基线提交 `e2911a8`：

- `src/gitee_key_scan/providers.py`：`PROVIDER_RULES + _magpie_context_rules()`
- `src/gitee_key_scan/magpie_presets.json`：63 个 Magpie preset

基线仓库实际位于 `C:\Users\BY9700\Desktop\ai-key-scanner\ai-key-scanner`（`e2911a8`
在该仓库内；父目录 `C:\Users\BY9700\Desktop\ai-key-scanner` 本身不是该提交所属的 git 仓库）。

## 文件

| 文件 | 内容 | 字节 | SHA-256 |
|---|---|---|---|
| `rules.json` | 72 条运行期规则，顶层为数组，顺序即 0.3.0 运行期顺序 | 28771 | `5412acd9e27f5329413ab147250369ad687ddcd923f1e5f79dc1b118c91e12cc` |
| `magpie_presets.json` | 原始 63 个 preset，顶层为数组，与 `e2911a8` blob 逐字节一致 | 191753 | `c4017ee7761ff9cc7144777ba49b383f1f3fd25169b40d70c76373aaf5905f90` |

两个文件入库内容均为 UTF-8 无 BOM、LF 换行（Windows 的 `core.autocrlf=true` 可能在
checkout 时显示 CRLF，不影响 JSON 语义）。`magpie_presets.json` 使用 git blob 的原始字节，
避免 Windows 上 `core.autocrlf=true` 的 worktree checkout 把 LF 转成 CRLF。

## 计数（冻结契约）

| 指标 | 值 | 说明 |
|---|---:|---|
| 规则总数 | 72 | `PROVIDER_RULES + _magpie_context_rules()` |
| 基础规则（`source = "base"`） | 23 | `providers.py` 中 `PROVIDER_RULES` 的原始顺序 |
| Magpie 派生规则（`source = "magpie"`） | 49 | 按 `magpie_presets.json` 文件顺序 |
| 厂商（唯一 `provider`） | 71 | 基础 22 + 派生 49；`openai` 在基础中占两条规则 |
| 唯一 `pattern` | 18 | 全部在基础规则中；49 条派生规则复用泛化 `sk-` |
| 泛化 `sk-` 规则 | 55 | 精确等于 `(?<![A-Za-z0-9_-])sk-[A-Za-z0-9_-]{20,}`：基础 6 + 派生 49 |
| Magpie preset | 63 | vendor 39 / relay 22 / local 2 |

注意：若按“以 `(?<![A-Za-z0-9_-])sk-` 开头”统计会得到 58 条，因为
`openai.project_key`、`anthropic.api_key`、`openrouter.api_key` 三条结构化规则也以
`sk-` 开头。设计报告中的 **55** 指共用泛化 pattern 的规则数，不是所有 `sk-` 前缀规则数。

基础的 23 条规则中：`require_context = true` 14 条，`require_key_label = true` 4 条
（`azure_openai`、`mistral`、`cohere`、`together`）。派生 49 条全部为
`require_context = true`、`require_key_label = false`。

## `rules.json` 结构

顶层是数组；每个元素固定为以下字段和顺序：

```json
{
  "provider": "openai",
  "key_type": "project_key",
  "pattern": "(?<![A-Za-z0-9_-])sk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{20,}",
  "confidence": 0.95,
  "require_context": false,
  "require_key_label": false,
  "context_patterns": [],
  "match_reason": "openai_structured_prefix",
  "source": "base"
}
```

- `source` 仅取 `base` 或 `magpie`；前 23 条为 `base`，后 49 条为 `magpie`。
- `pattern` 保留 Python `re` 原文，包括负向后视 `(?<!...)`；冻结数据不做 Rust 方言改写。
- `context_patterns` 保留 Python `re.escape()` 的输出（如 `\ `、`\(`、`\-`）；
  匹配语义为 Python 的 `re.search(pattern, context, re.IGNORECASE)`，扫描器上下文窗口为 ±240 字节。
- `confidence` 为 `0.0..=1.0` 的浮点数；派生规则固定 `0.5`。

## Magpie 派生规则

`_magpie_context_rules()` 的算法（按 preset 文件顺序）：

1. 跳过 `kind == "local"` 的 preset：`ollama`、`lmstudio`。
2. 跳过 `id` 已存在于基础规则 provider 集合的 preset，共 12 个：
   `anthropic`、`deepseek`、`fireworks`、`groq`、`mistral`、`moonshot`、`openai`、
   `openrouter`、`siliconflow`、`together`、`xai`、`zhipu`。
   （63 − 2 local − 12 已存在 = 49 条派生规则。）
3. 按以下顺序构造 `context_patterns`，去重但保留首次出现顺序：
   1. `re.escape(id)`；
   2. 若 `name.lower() != id.lower()`，追加 `re.escape(name)`；
   3. preset 的 `chat`、`responses`、`anthropic` URL 的 `netloc`（小写）各一条；
   4. `regions[]` 中每个 region 的 `chat`、`responses`、`anthropic` URL 的 `netloc`（小写）。
4. 生成规则：`key_type = "api_key"`、`pattern = 泛化 sk-`、`confidence = 0.5`、
   `require_context = true`、`require_key_label = false`、
   `match_reason = "magpie_preset_context"`、`source = "magpie"`。

49 个派生 provider（按文件顺序）：

```
google, moonshot-cn, kimi-code, kimi-code-cn, zai, minimax, minimax-cn, stepfun,
stepfun-cn, xiaomi, longcat, baidu-qianfan, tencent-cloud, huaweicloud, volcengine,
qwen, qwen-cn, qwen-token-plan, bailian-token-plan, alibaba-token-plan,
qwencloud-token-plan, qwencloud, voyage, bedrock, bedrock-mantle, ollama-cloud,
nous, vercel, gmicloud, opencode-go, clinepass, opencode-zen, kilo, commandcode,
fireworks-nexus, nvidia, modelscope, aihubmix, pipellm, 302ai, cherryin, yylx,
aigocode, typesafe, vercel-jev, cloudflare-jev, bailian-decision, qwen-decision,
volcengine-decision
```

## pattern 可编译性

Python 的负向后视不是 Rust `regex` crate 的语法。`tests/data_contract.rs` 使用
测试依赖 `fancy-regex`（仅 dev-dependency，不是运行期依赖）直接编译两个 JSON 中的原始文本，
验证每条规则 `pattern`（72 条）和每个 `context_patterns`（206 个）都可编译，并断言后视行为：
泛化 `sk-` 不匹配被 `[A-Za-z0-9_-]` 前缀的字符串。

如果后续 `akc-rules` 实现选择 `regex`/`regex-automata`，必须在引擎侧把固定宽度的
负向后视拆成边界检查（或保留 `fancy-regex`）；**不要改 `rules.json` 里的 pattern 文本**。

## 重新生成

以下命令只用于一次性抽取，生成的脚本不写入仓库。抽取需要 Python 3.12，并在干净
worktree 中导入 `e2911a8` 的模块；重新生成后的测试需要 Rust 工具链：

```powershell
$repo = 'C:\Users\BY9700\Desktop\ai-key-scanner\ai-key-scanner'
$wt   = Join-Path $env:TEMP 'akc-py-e2911a8'
git -C $repo worktree add --detach $wt e2911a8
$env:PYTHONPATH = "$wt/src"

@'
import json
import subprocess
from pathlib import Path

from gitee_key_scan import providers

repo = Path(r"C:\Users\BY9700\Desktop\ai-key-scanner\ai-key-scanner")
out = Path(r"C:\Users\BY9700\Desktop\ai-key-scanner\ai-key-scanner-rust\crates\akc-rules\data")

rules = providers.PROVIDER_RULES
assert len(rules) == 72
assert len(rules[:23]) == 23
assert all(r.match_reason != "magpie_preset_context" for r in rules[:23])
assert all(r.match_reason == "magpie_preset_context" for r in rules[23:])

fields = (
    "provider", "key_type", "pattern", "confidence", "require_context",
    "require_key_label", "context_patterns", "match_reason", "source",
)
out_rules = []
for index, rule in enumerate(rules):
    out_rules.append({
        "provider": rule.provider,
        "key_type": rule.key_type,
        "pattern": rule.pattern,
        "confidence": rule.confidence,
        "require_context": rule.require_context,
        "require_key_label": rule.require_key_label,
        "context_patterns": list(rule.context_patterns),
        "match_reason": rule.match_reason,
        "source": "base" if index < 23 else "magpie",
    })
assert all(tuple(item) == fields for item in out_rules)
with (out / "rules.json").open("w", encoding="utf-8", newline="\n") as handle:
    json.dump(out_rules, handle, ensure_ascii=False, indent=2)
    handle.write("\n")

# 用 git blob，而不是 worktree checkout，避免 core.autocrlf 改写换行。
blob = subprocess.run(
    ["git", "-C", str(repo), "cat-file", "blob",
     "e2911a8:src/gitee_key_scan/magpie_presets.json"],
    check=True,
    capture_output=True,
).stdout
assert blob[:3] != b"\xef\xbb\xbf"
(out / "magpie_presets.json").write_bytes(blob)
print("regenerated", len(out_rules), "rules and", len(json.loads(blob)), "presets")
'@ | python -

git -C $repo worktree remove --force $wt
```

注意：导入后不要再次调用 `providers._magpie_context_rules()` 来数派生规则——
模块层已经把 `PROVIDER_RULES` 重绑定为“基础 + 派生”，函数内的 `existing` 会包含
派生 provider，二次调用返回空元组。派生规则直接取导入后 `PROVIDER_RULES` 的第
24–72 条即可。

重新生成后运行：

```powershell
cargo test -p akc-rules
```

`tests/data_contract.rs` 会断言 72 / 71 / 18 / 55、base 23 / magpie 49、preset 63，
以及所有 pattern 可编译。
