# GenAI Hub 模型下拉列表完整展示 —— 规格说明

> 英文版：[genaihub-model-select.en.md](./genaihub-model-select.en.md)
>
> 状态：草案，待评审 · 分支：`fix/genaihub-model-select`（基于 `main`）· 范围：只改前端

## 1. 背景与问题

在「AI 配置」中把 Provider 设为 **GenAI Hub** 并点「登录并加载模型」后，提示里说加载了 N 个模型，但模型下拉框只列出一两项，甚至一项都没有。用户只能自己记住模型名再手动输入。

## 2. 根因分析

### 2.1 后端返回的是完整列表（不是根因）

在正在运行的后端（QA 环境）上调用 `GET /api/v1/llm-configs/{id}/genaihub/models`，返回了 **38** 个模型：

| 类别 | 数量 | 示例 |
| --- | --- | --- |
| 云端，支持工具调用 | 29 | `gaih-gpt-5-1`、`gaih-gpt-4-1`、`gaih-deepseek-v4-pro`、`gaih-kimi-k2.6` |
| 云端，不支持工具调用 | 5 | `gaih-gpt-6-sol`、`gaih-gpt-6.2-astra` |
| On-prem | 4 | `deepseek-v4-flash`、`qwen3-coder-next` |

后端 `catalog.filter_deployments` 会过滤掉一部分模型：Claude（`ai-foundry-anthropic`）、embedding/audio/image/realtime/codex 等，`chatCompletion` 不为 true 的，以及已下线的 o 系列。这些模型本来就不能用于 SQL Agent，**保持现状**（已与需求方确认）。

### 2.2 前端 AutoComplete 按当前值过滤（根因）

`frontend/src/pages/LLMConfigPage.tsx` 的模型字段是 antd `AutoComplete`，配置如下：

```tsx
filterOption={(input, option) => String(option?.value ?? '').toLowerCase().includes(input.toLowerCase())}
```

AutoComplete 拿来过滤的 `input` 就是输入框**当前的值**。而这个值几乎总是非空：

- 新建配置时，`handleAdd` 默认填入 `gpt-4o`；
- 登录成功后，`handleGenaihubLogin` 会自动改成 `gaih-gpt-5-1`；
- 编辑已有配置时，填入的是已保存的模型名。

于是展开下拉时，只剩名字里包含当前值的选项。比如当前值是 `gaih-gpt-5-1`，就只剩 `gaih-gpt-5-1` 一项；当前值是 `gpt-4o`，只剩 `gaih-gpt-4o` 和 `gaih-gpt-4o-mini`。要看到全部选项，用户得先把输入框清空，而这一点并不明显。

## 3. 目标与非目标

**目标**

1. 展开下拉时始终显示后端返回的**全部**模型，不受当前值影响。
2. 可以输入关键字搜索过滤。
3. 仍然允许手动输入目录里没有的模型名，例如新上线但目录还没同步的模型，或登录前先填写。
4. 按类别分组显示，一眼区分能不能用。

**非目标**

- 不改后端过滤规则、接口和缓存。Python 和 Rust 后端都不改。
- 不改 OpenAI 兼容 Provider 的模型输入框（它没有目录）。
- 不改登录流程、默认模型选择逻辑和 Claude 拒绝校验。

## 4. 设计

### 4.1 控件：可搜索的 Select，并支持自定义值

把 GenAI Hub 分支下的 `AutoComplete` 换成 antd `Select`，属性如下：

| 属性 | 值 | 说明 |
| --- | --- | --- |
| `showSearch` | `true` | 可以输入关键字 |
| `filterOption` | 按选项 `value`（模型名）做不区分大小写的包含匹配 | 只按**搜索框里输入的文字**过滤，与已选的值无关，这样展开时总能看到全部 |
| `onSearch` | 记录搜索文本 `modelSearch` | 用来生成「自定义」选项 |
| `allowClear` | `false` | 模型是必填项 |
| `placeholder` | `gaih-gpt-5-1` | 保持不变 |
| `notFoundContent` | 还没加载目录时显示 `llm.genaihub.modelHint` | 提示先登录 |
| `popupMatchSelectWidth` | `true` | — |

**怎样支持自定义值。** antd `Select` 本身不能自由输入，按下面的规则补充一个「自定义」分组：

1. 搜索文本 `modelSearch.trim()` 非空，且在目录里没有完全相同的名字时，在「自定义」分组中加入一个选项，`value` 为搜索文本，标签为「使用自定义模型名：xxx」。选中它（回车或点击）后，表单值就是这个文本。
2. 表单的当前值不为空且不在目录里时（例如已保存的自定义名，或者还没登录），也把它作为一个选项放进「自定义」分组，保证 Select 能正常显示当前值。
3. 选中某项或下拉框关闭后，清空 `modelSearch`。

### 4.2 分组

`options` 采用 antd 的分组结构 `[{ label, title, options }]`，按下面的顺序排列，空的分组不显示：

| 顺序 | 分组 | 条件 | 选项上的标签 |
| --- | --- | --- | --- |
| 1 | 云端模型 | `!onprem && supports_tools` | — |
| 2 | 云端模型（不支持工具调用） | `!onprem && !supports_tools` | 橙色「不支持工具」 |
| 3 | On-prem 模型 | `onprem` | 紫色「On-prem」；不支持工具的再加橙色标签 |
| 4 | 自定义 | 见 4.1 | — |

每个分组内部沿用后端返回的顺序（后端已按名字排好序）。分组标题后面显示该分组在目录中的模型数，例如「云端模型（29）」。「自定义」分组**放在最后**，标题不带数量：这样搜索时按回车会优先选中第一个目录匹配项；只有没有任何目录匹配时，自定义选项才是唯一（第一个）选项。

### 4.3 其他行为（保持不变）

- 登录成功后，如果当前值为空或不以 `gaih-` 开头，并且目录里有 `gaih-gpt-5-1`，就自动选中它。
- 编辑配置时，用已有登录拉取目录（不会弹浏览器）。
- 切换 Provider 或环境时，清空 `gaihModels`。
- 校验规则不变：必填；`gaih-claude*` 直接拒绝；不在目录里只给警告。
- 字段下方的提示文字（「已加载 N 个模型」或「请先登录」）不变。
- 选中不支持工具的模型时，仍显示原来的 `noToolsWarning` 提示。

### 4.4 新增 i18n 文案（`zh.json` / `en.json`）

| key | 中文 | English |
| --- | --- | --- |
| `llm.genaihub.groupCustom` | 自定义 | Custom |
| `llm.genaihub.groupCloud` | 云端模型 | Cloud models |
| `llm.genaihub.groupCloudNoTools` | 云端模型（不支持工具调用） | Cloud models (no tool calling) |
| `llm.genaihub.groupOnprem` | On-prem 模型 | On-prem models |
| `llm.genaihub.useCustomModel` | 使用自定义模型名：{name} | Use custom model name: {name} |

## 5. 影响范围

| 文件 | 改动 |
| --- | --- |
| `frontend/src/pages/LLMConfigPage.tsx` | `AutoComplete` 换成 `Select`，新增 `modelSearch` 状态和分组选项的构造 |
| `frontend/src/i18n/locales/zh.json`、`en.json` | 新增上表中的 key |
| `docs/specs/genaihub-model-select.{zh,en}.md` | 本文档 |

没有接口变更，也没有数据库变更，Python 和 Rust 后端都不受影响，所以同一份前端在 0.1.x（Python）和 0.2.x（Rust）上表现一致。

## 6. 验收标准

1. 新建 GenAI Hub 配置并登录成功后，模型自动变成 `gaih-gpt-5-1`。此时展开下拉，能看到后端返回的全部模型（QA 环境约 38 个），并按「云端 / 云端不支持工具 / On-prem」分组。
2. 编辑一个已保存为 `gaih-gpt-4o` 的配置并展开下拉，显示全部模型，`gaih-gpt-4o` 处于选中状态。
3. 输入 `deepseek`，只显示名字里含 deepseek 的模型，分组保留。
4. 输入一个目录里没有的名字（如 `gaih-new-model`），下拉中只剩「自定义」分组，显示「使用自定义模型名：gaih-new-model」。选中后保存成功，字段下方出现「不在目录中」的警告，但不阻止保存。
5. 编辑一个保存了自定义名的配置，下拉框能正常显示这个名字，并把它放在「自定义」分组里。
6. 未登录时，下拉中没有目录模型（只在「自定义」分组里显示当前值；什么都没有时显示「请先登录」提示）；但仍能输入并选中自定义名。
7. 输入 `gaih-claude-x` 并选中，仍然会被校验拒绝。
8. 选中 `gaih-gpt-6-sol`，显示橙色「不支持工具」标签和 `noToolsWarning` 提示。
9. OpenAI 兼容 Provider 的模型输入框行为不变。
10. `npm run build`（`tsc -b && vite build`）通过。

## 7. 测试

前端没有单元测试框架。按第 6 节手动验收，结合 `npm run build` 做类型检查和构建验证。

## 8. 发布

在本分支提 PR 合入 `main`。如有需要，可以 cherry-pick 到 `feat/rust-backend`，随 Rust 预览版一起发布；前端代码在两个分支上相同，不会冲突。
