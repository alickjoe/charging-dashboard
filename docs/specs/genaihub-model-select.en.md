# GenAI Hub model dropdown shows the full catalog — Spec

> 中文版: [genaihub-model-select.zh.md](./genaihub-model-select.zh.md)
>
> Status: draft, pending review · Branch: `fix/genaihub-model-select` (from `main`) · Scope: frontend only

## 1. Background and problem

In **AI Config**, a user sets the provider to **GenAI Hub** and clicks **Login & load models**. The success toast reports N models, but the model dropdown lists only one or two of them, sometimes none. Users have to remember model names and type them by hand.

## 2. Root cause

### 2.1 The backend returns the full list (not the cause)

`GET /api/v1/llm-configs/{id}/genaihub/models` on the running backend (QA env) returned **38** models:

| Category | Count | Examples |
| --- | --- | --- |
| Cloud, supports tool calling | 29 | `gaih-gpt-5-1`, `gaih-gpt-4-1`, `gaih-deepseek-v4-pro`, `gaih-kimi-k2.6` |
| Cloud, no tool calling | 5 | `gaih-gpt-6-sol`, `gaih-gpt-6.2-astra` |
| On-prem | 4 | `deepseek-v4-flash`, `qwen3-coder-next` |

The backend's `catalog.filter_deployments` hides some deployments:

- Claude (`ai-foundry-anthropic`);
- embedding, audio, image, realtime and codex models;
- anything where `chatCompletion` is not true;
- the retired o-series.

None of these work with the SQL agent, so they **stay hidden**. The requester confirmed this.

### 2.2 The frontend AutoComplete filters by the current value (the cause)

The model field in `frontend/src/pages/LLMConfigPage.tsx` is an antd `AutoComplete` with:

```tsx
filterOption={(input, option) => String(option?.value ?? '').toLowerCase().includes(input.toLowerCase())}
```

AutoComplete passes the field's **current value** as `input`, and that value is almost never empty:

- `handleAdd` prefills `gpt-4o` for a new config.
- `handleGenaihubLogin` switches it to `gaih-gpt-5-1` after login.
- Editing a config loads the saved model name.

So when the dropdown opens, it shows only options whose name contains the current value. With `gaih-gpt-5-1`, only that one item is left. With `gpt-4o`, only `gaih-gpt-4o` and `gaih-gpt-4o-mini` remain. To see everything, the user would have to clear the field first, which is not obvious.

## 3. Goals and non-goals

**Goals**

1. Opening the dropdown always shows **every** model the backend returned, whatever the current value is.
2. Users can type keywords to filter the list.
3. Users can still type a model name that is not in the catalog. Examples: a new deployment the catalog does not list yet, or filling in the field before logging in.
4. Models are grouped by category so it is clear which ones are usable.

**Non-goals**

- No change to the backend filter, API or cache. Neither the Python nor the Rust backend changes.
- No change to the model input of the OpenAI-compatible provider, which has no catalog.
- No change to the login flow, the default-model logic or the Claude rejection rule.

## 4. Design

### 4.1 Control: searchable Select with custom values

In the GenAI Hub branch, replace `AutoComplete` with an antd `Select`:

| Prop | Value | Notes |
| --- | --- | --- |
| `showSearch` | `true` | Users can type keywords. |
| `filterOption` | Case-insensitive substring match on the option `value` (the model name) | Filters only by **the typed search text**, never by the selected value, so opening the dropdown always shows everything. |
| `onSearch` | Stores the search text in `modelSearch` | Used to build the custom option. |
| `allowClear` | `false` | The model is required. |
| `placeholder` | `gaih-gpt-5-1` | Unchanged. |
| `notFoundContent` | `llm.genaihub.modelHint` while no catalog is loaded | Prompts the user to log in first. |
| `popupMatchSelectWidth` | `true` | — |

**Custom values.** antd `Select` does not accept free text, so a **Custom** group is added:

1. If `modelSearch.trim()` is non-empty and does not exactly match a catalog name, add an option to the Custom group. Its `value` is the search text and its label is "Use custom model name: xxx". Pressing Enter or clicking it sets the form value to that text.
2. If the current form value is non-empty and not in the catalog (a saved custom name, or not logged in yet), add it to the Custom group as well so the Select can display it.
3. Clear `modelSearch` after a selection or when the dropdown closes.

### 4.2 Groups

`options` uses antd's grouped shape `[{ label, title, options }]`. Groups appear in this order, and empty groups are hidden:

| Order | Group | Condition | Tags on each option |
| --- | --- | --- | --- |
| 1 | Cloud models | `!onprem && supports_tools` | — |
| 2 | Cloud models (no tool calling) | `!onprem && !supports_tools` | Orange "no tools" tag |
| 3 | On-prem models | `onprem` | Purple "On-prem" tag; plus the orange tag if it has no tool support |
| 4 | Custom | See 4.1 | — |

Within each group, options keep the backend order, which is already sorted by name. Each group title shows how many catalog models it holds, e.g. "Cloud models (29)". The Custom group comes **last** and has no count, so pressing Enter while searching picks the first catalog match; the custom option is the only (first) option only when nothing in the catalog matches.

### 4.3 Unchanged behaviour

- After login, if the current value is empty or does not start with `gaih-`, and the catalog contains `gaih-gpt-5-1`, that model is selected automatically.
- Editing a config fetches the catalog with the existing login only, without opening a browser.
- Changing the provider or environment clears `gaihModels`.
- Validation is unchanged: the field is required, `gaih-claude*` is rejected, and a name outside the catalog only produces a warning.
- The hint text under the field ("N models loaded" or "log in first") is unchanged.
- Selecting a no-tools model still shows the existing `noToolsWarning` alert.

### 4.4 New i18n keys (`zh.json` / `en.json`)

| key | 中文 | English |
| --- | --- | --- |
| `llm.genaihub.groupCustom` | 自定义 | Custom |
| `llm.genaihub.groupCloud` | 云端模型 | Cloud models |
| `llm.genaihub.groupCloudNoTools` | 云端模型（不支持工具调用） | Cloud models (no tool calling) |
| `llm.genaihub.groupOnprem` | On-prem 模型 | On-prem models |
| `llm.genaihub.useCustomModel` | 使用自定义模型名：{name} | Use custom model name: {name} |

## 5. Impact

| File | Change |
| --- | --- |
| `frontend/src/pages/LLMConfigPage.tsx` | Replace `AutoComplete` with `Select`; add the `modelSearch` state and build the grouped options |
| `frontend/src/i18n/locales/zh.json`, `en.json` | Add the keys above |
| `docs/specs/genaihub-model-select.{zh,en}.md` | This document |

There are no API or database changes, and neither the Python nor the Rust backend is affected. The same frontend therefore behaves the same on 0.1.x (Python) and 0.2.x (Rust).

## 6. Acceptance criteria

1. Create a GenAI Hub config and log in. The model becomes `gaih-gpt-5-1`. Opening the dropdown shows every model the backend returned (about 38 on QA), grouped as Cloud / Cloud no-tools / On-prem.
2. Edit a config saved with `gaih-gpt-4o` and open the dropdown. All models are listed and `gaih-gpt-4o` is selected.
3. Type `deepseek`. Only models whose name contains deepseek are shown, and the groups remain.
4. Type a name that is not in the catalog (e.g. `gaih-new-model`). Only the Custom group remains, showing "Use custom model name: gaih-new-model". After selecting it, saving succeeds; a "not in catalog" warning appears but does not block saving.
5. Edit a config that has a custom name saved. The name is displayed correctly and listed in the Custom group.
6. When not logged in, the dropdown lists no catalog models (only the current value, if any, under Custom; with nothing to show it displays the log-in hint), but a custom name can still be typed and selected.
7. Typing and selecting `gaih-claude-x` is still rejected by validation.
8. Selecting `gaih-gpt-6-sol` shows the orange "no tools" tag and the `noToolsWarning` alert.
9. The model input of the OpenAI-compatible provider is unchanged.
10. `npm run build` (`tsc -b && vite build`) passes.

## 7. Testing

The frontend has no unit-test framework. Use the manual checks in §6 together with `npm run build` for type checking and the build.

## 8. Release

Open a PR from this branch into `main`. If needed, cherry-pick the change onto `feat/rust-backend` to ship it with the Rust preview. The frontend code is identical on both branches, so there are no conflicts.
