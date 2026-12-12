# akc-verify 冻结路由目录

`catalog.json` 是验证层路由目录的**冻结事实**，从 Python 基线一次性导出，运行时只读、不在构建或运行期
访问网络。任何变更都必须重新导出并同时更新本文件与 `tests/catalog_contract.rs` 的计数断言。

- 来源仓库：`ai-key-scanner`（Python 0.3.0 + 验证层）
- 来源 commit：`bab50240034cc2bd27a4d8fd27e3feb8b5f9c9fc`（`bab5024`）
- 导出入口：`src/gitee_key_scan/verification/registry.py::all_provider_routes()`
- 相关源文件：
  - `src/gitee_key_scan/validation.py`（`ProviderSpec`、`PROVIDER_SPECS`、`MAGPIE_REGION_SPECS`、
    `_load_magpie_presets`、`_apply_registry_metadata`）
  - `src/gitee_key_scan/verification/registry.py`（`RouteSpec`、`_spec_routes`、`provider_routes`）
  - `src/gitee_key_scan/key_rules.py`（`PROVIDER_FAMILIES`、`canonical_family`）
  - `src/gitee_key_scan/magpie_presets.json`（63 个 Magpie preset，验证层启动时载入）
- 生成文件：`catalog.json`，166,117 字节，SHA-256
  `aa115ccda92831a1aca948423bede788f5e276174a9bc88669fc2707799a4d43`
  （按 LF 规范化内容计；本机 `core.autocrlf=true` 时 Git 检出的工作区副本可能变为 CRLF，
  字节数/哈希随之变化，JSON 语义不变）
- 编码与格式：UTF-8 **无 BOM**、LF 换行、2 空格缩进、末尾换行；顶层是 322 个对象的 JSON 数组；
  对象键按 `RouteSpec` 声明顺序排列。

## 1. 计数与分布

| 指标 | 值 | 口径 |
| --- | ---: | --- |
| route | **322** | `catalog.json` 顶层数组元素数 |
| provider | **77** | 去重后的 `provider_id` |
| preset | **63** | 绑定 Magpie preset 的 provider（`ProviderSpec.preset_kind` 非空） |
| region-plan | **68** | `region` 非空时去重 `(provider_id, region, plan)`；等于 `MAGPIE_REGION_SPECS` 条目总数 |
| supported | **307** | `supported == true` |
| special | **15** | `supported == false` |
| region 族 | **16** | `region` 非空时去重 `provider_id` |
| family | 57 | 去重后的 `family`（附加观测） |
| region route 行 | 180 | `region` 非空的路由行（协议展开后，不等于 region-plan 数） |
| models_unauthenticated | 9 | `models_unauthenticated == true` |

协议分布（总和 322）：

| protocol | route 数 | 占比 |
| --- | ---: | ---: |
| `openai_chat` | 133 | 41.3% |
| `anthropic` | 102 | 31.7% |
| `responses` | 64 | 19.9% |
| `decision` | 14 | 4.3% |
| `multi_field` | 9 | 2.8% |

其他分布：

- `route_origin`：`official` 267 / `relay` 55。
- `adapter_version`：322 条全部为 `v2`。
- `models_unauthenticated == true` 的 9 条：`openrouter` 3、`longcat` 3、`nvidia` 1、`modelscope` 2。
- 最大 provider：`bedrock-mantle` **51 条**（17 个 region × 3 个协议），对应设计报告 §5.4 的
  “51-route `bedrock-mantle` 无截断”验收点。

## 2. `RouteSpec` 13 字段

| # | 字段 | 类型 | 语义 / 空值规则 |
| ---: | --- | --- | --- |
| 1 | `provider_id` | string | 厂商标识；恒非空 |
| 2 | `family` | string | `canonical_family(provider) or provider`（`key_rules.PROVIDER_FAMILIES`）；恒非空，57 个取值 |
| 3 | `preset_id` | string | Python registry 对每条 route 都写入 `provider_id`；本冻结中恒等于 `provider_id` |
| 4 | `region` | string | Magpie region id（如 `us-east-1`、`cn`、`plan-sgp`）；非 region 路由为空（142 条） |
| 5 | `plan` | string | `spec.plan or spec.preset_kind`：preset 基础路由为 `vendor`/`relay`/`local`，region 路由为 region 展示名（如 `Pay as you go`、`Plan · China`），未提供展示名时回退为 region id（如 `bedrock-mantle` 的 `ap-southeast-1`），原生 provider 为空（14 条）；`region` 非空时 `plan` 必非空 |
| 6 | `protocol` | string | `openai_chat` / `anthropic` / `responses` / `decision` / `multi_field`；恒非空 |
| 7 | `base_url` | string | 对应协议的探测 URL；仅 `multi_field` 为空（9 条），其余 313 条非空 |
| 8 | `auth_endpoint` | string | 认证/模型探测端点；仅 `multi_field`（9 条中的 3 条无模型端点）或公共模型列表（`models_unauthenticated == true`）允许为空；空值共 9 条 |
| 9 | `models_endpoint` | string | `models_list_url or models_url`；仅 3 条 `multi_field`（`azure_openai`、`aws_bedrock`、`mineru`）为空；所有 supported 路由非空 |
| 10 | `models_unauthenticated` | bool | 模型列表无需鉴权（公共模型目录）；true 共 9 条 |
| 11 | `supported` | bool | `spec.supported and protocol != "multi_field" and base_url`；false 即 special |
| 12 | `route_origin` | string | `official` / `relay`（`preset_kind == "relay"` 时为 relay）；`manual` 只在运行时合成，不在目录中 |
| 13 | `adapter_version` | string | 恒为 `v2`（`RouteSpec` 默认值） |

### 空值计数（供测试锁定）

| 字段 | 空值条数 | 说明 |
| --- | ---: | --- |
| `provider_id` / `family` / `preset_id` / `protocol` / `route_origin` / `adapter_version` | 0 | 恒非空 |
| `base_url` | 9 | 全部是 `multi_field` |
| `auth_endpoint` | 9 | 3 条无端点的 `multi_field` + 6 条公共模型列表路由（`longcat` 3、`nvidia` 1、`modelscope` 2） |
| `models_endpoint` | 3 | `azure_openai`、`aws_bedrock`、`mineru`（均为 `multi_field`） |
| `region` | 142 | 基础/preset 路由 |
| `plan` | 14 | 14 个无 Magpie preset 的原生 provider |

## 3. 去重键、顺序与选择口径

- 去重键与 Python `provider_routes()` 完全一致：
  `(provider_id, region, plan, protocol, base_url)`；322 条全部唯一。
- 顺序与 `all_provider_routes()` 一致：按 `PROVIDER_SPECS` 插入顺序遍历 provider；每个 provider 先基础
  spec、后 `MAGPIE_REGION_SPECS` 的 region spec；协议候选顺序为
  `chat_url → responses_url → anthropic_url → gemini_url → decide_url`，全空时回退为单条 `multi_field`。
- 不做排序、不做 URL 归一化；URL 保留 Python 原值（含尾斜杠与 `{WorkspaceId}` 占位符）。
- `family` 按 `key_rules.canonical_family()` 回退到 provider id，因此 77 个 provider 只产生 57 个 family。

## 4. 63 preset / 68 region-plan / 16 region 族的定义

这三项无法只靠 `provider_id` 或 `preset_id` 直接计数（该字段对原生 provider 与 preset 都等于 provider id），
测试按以下已验证规则重建：

- **63 preset**：`src/gitee_key_scan/magpie_presets.json` 共 63 条（39 `vendor` + 22 `relay` + 2 `local`）。
  在目录中表现为 60 个带 kind-plan（`vendor`/`relay`/`local`）基础路由的 provider，加上 3 个只以 region
  计划出现的 preset：`bedrock`、`bedrock-mantle`、`qwencloud`。
  `volcengine_ark` 是原生 provider 的历史别名：`validation.py` 把 `volcengine` 的 region spec 复制给它；
  它的 3 条 region-plan 与 `volcengine` 完全相同，但**不是** Magpie preset，故不计入 63。
- 其余 14 个原生 provider（无 Magpie preset）：
  `aws_bedrock`、`azure_openai`、`cerebras`、`cohere`、`dashscope`、`elevenlabs`、`fal`、`google_ai`、
  `huggingface`、`mineru`、`perplexity`、`replicate`、`stability`、`volcengine_ark`。
- **68 region-plan**：`MAGPIE_REGION_SPECS` 的 16 个 provider 共 68 条 region 条目；目录中即
  `region` 非空时去重 `(provider_id, region, plan)` 的数量。68 条 region-plan 展开为 180 条协议路由
  （2 条只展开 1 个协议、20 条展开 2 个、46 条展开 3 个：`2×1 + 20×2 + 46×3 = 180`）。
- **16 region 族**：带 region-plan 的 16 个 provider = 15 个 Magpie preset + `volcengine_ark` 别名。

## 5. 15 条 special（`supported == false`）

| 原因 | 条数 | provider / protocol |
| --- | ---: | --- |
| 无 keyed endpoint（`multi_field`） | 9 | `huggingface`、`replicate`、`google_ai`、`stability`、`elevenlabs`、`fal`、`azure_openai`、`aws_bedrock`、`mineru`，各 1 条 |
| 本地服务无需 API key（`plan == local`） | 4 | `ollama`：`openai_chat`、`anthropic`、`decision`；`lmstudio`：`openai_chat` |
| endpoint 依赖用户 workspace id | 2 | `bailian-decision`：`openai_chat`、`decision`，URL 含 `{WorkspaceId}` |

9 条 `multi_field` 中，6 条仍保留模型/认证端点（`huggingface`、`replicate`、`google_ai`、`stability`、
`elevenlabs`、`fal`），`azure_openai`、`aws_bedrock`、`mineru` 三个字段全空。

## 6. 生成方法（一次性，不在仓库保留脚本）

在基线仓库 HEAD 为 `bab5024` 且工作区干净时执行；不写入 `.py` 文件，不提交生成脚本
（SPEC §1：仓库内不得出现 Python 文件）。

PowerShell（Windows）：

```powershell
$env:PYTHONPATH = "C:\Users\BY9700\Desktop\ai-key-scanner\ai-key-scanner\src"
@'
import json
from pathlib import Path
from gitee_key_scan.verification.registry import all_provider_routes

FIELDS = [
    "provider_id", "family", "preset_id", "region", "plan", "protocol",
    "base_url", "auth_endpoint", "models_endpoint", "models_unauthenticated",
    "supported", "route_origin", "adapter_version",
]
routes = all_provider_routes()
data = [{field: getattr(route, field) for field in FIELDS} for route in routes]
out = Path(r"C:\Users\BY9700\Desktop\ai-key-scanner\ai-key-scanner-rust\crates\akc-verify\data\catalog.json")
with out.open("w", encoding="utf-8", newline="\n") as handle:
    json.dump(data, handle, ensure_ascii=False, indent=2)
    handle.write("\n")
print(f"wrote {len(data)} routes, {out.stat().st_size} bytes")
'@ | python -
```

等价 POSIX shell：把 `@' ... '@ | python -` 换成 `python - <<'PY' ... PY`，并设置等价 `PYTHONPATH`。

要点：

- 只导出 `all_provider_routes()`；不要自行遍历 `PROVIDER_SPECS`，否则会漏掉 region spec 或重复。
- `ensure_ascii=False` 保留 region plan 中的 `·` 等非 ASCII 字符；`newline="\n"` 保证 LF；`utf-8`
  且不写 BOM。
- 导入前确认 `bab5024`；导出后核对 322/77/63/68/307/15/16 与协议分布，再更新本文件的 SHA-256/字节数。

## 7. 测试

`tests/catalog_contract.rs` 是目录的机器契约，`cargo test -p akc-verify` 必须全绿。它断言：

- 顶层 322 条，每条恰好 13 个字段、类型正确、键集合无增减；文件无 UTF-8 BOM。
- 77 provider、57 family、307 supported + 15 special、9 `models_unauthenticated`。
- 协议分布 133/102/64/14/9；`route_origin` 267/55；`adapter_version` 全为 `v2`。
- 180 条 region 路由、68 个 region-plan、16 个 region provider。
- 63 个 preset（60 kind-plan + 3 region-only；`volcengine_ark` 别名不计数且与 `volcengine` region 计划一致）。
- 13 字段的空值/非空约束与 15 条 special 的原因分类（9 + 4 + 2）。
- `bedrock-mantle` 的 51 条路由完整（17 region × 3 协议），不截断。
- 去重键唯一（322），与 Python `provider_routes()` 一致。
