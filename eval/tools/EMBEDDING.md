# Qsql E3 本機 GPU 向量化（Embedding）流程

本文件說明 E3 里程碑用來把 zh-TW 語料（約 10 萬～30 萬段落、約 4 萬個問題）轉成向量的本機工具：
環境建置、模型來源與授權、`embed.py` 用法、實測吞吐量與已知注意事項。

- 工具：`F:\coding\AI\Qsql\eval\tools\embed.py`
- 虛擬環境：`F:\coding\AI\Qsql\eval\.venv`
- Hugging Face 快取（模型權重）：`F:\coding\AI\hf-cache`（`HF_HOME`）
- 硬體：NVIDIA GeForce RTX 3090 24 GB、驅動 596.49（支援 CUDA 13.2）、32 GB RAM、Windows 11

---

## 1. 環境建置

### 1.1 建立虛擬環境與安裝套件

C: 槽空間有限，所以 venv、uv 快取與模型權重全部放在 F:。
Anaconda 的 base 環境只用來提供 Python 3.13 直譯器給 `uv venv`，不在 base 裡安裝任何東西。

```bat
uv venv --python 3.13 F:\coding\AI\Qsql\eval\.venv

set UV_CACHE_DIR=F:\coding\AI\Qsql\eval\.uv-cache
set PY=F:\coding\AI\Qsql\eval\.venv\Scripts\python.exe

:: PyTorch：官方 wheel index，CUDA 13.2 版（驅動 596.49 支援到 CUDA 13.2）
uv pip install --python %PY% torch torchvision --index-url https://download.pytorch.org/whl/cu132

:: 其餘套件（transformers 固定 5.20.0：Nemotron 模型卡指定的測試版本）
uv pip install --python %PY% "transformers==5.20.0" "sentence-transformers[image]>5.4" accelerate safetensors numpy tqdm huggingface_hub pillow
```

> `torchvision` 是 `sentence-transformers[image]` 的相依套件；務必從同一個 cu132 index 安裝，
> 否則 PyPI 會裝到 `+cpu` 版本（可以用，但 import 時會有版本警告）。

### 1.2 實際安裝版本（2026-11-01）

| 套件 | 版本 |
|---|---|
| Python | 3.13.9 |
| torch | 2.15.0+cu132（CUDA 13.2、cuDNN 9.26） |
| torchvision | 0.29.2+cu132 |
| transformers | 5.20.0 |
| sentence-transformers | 6.2.0 |
| accelerate | 1.15.0 |
| safetensors | 0.8.0 |
| numpy | 2.5.4 |
| tqdm | 4.70.1 |
| huggingface_hub | 2.4.0（hf-xet 1.8.0） |
| tokenizers | 0.23.3 |

### 1.3 驗證 CUDA

```bat
%PY% -c "import torch; print(torch.__version__, torch.version.cuda, torch.cuda.is_available(), torch.cuda.get_device_name(0))"
```

預期輸出：`2.15.0+cu132 13.2 True NVIDIA GeForce RTX 3090`

### 1.4 HF_HOME（模型快取位置）

所有模型權重都放在 `F:\coding\AI\hf-cache`（實際檔案在 `hub\models--<org>--<name>\`）。
`embed.py` 在 `import transformers` 之前就會執行 `os.environ.setdefault("HF_HOME", r"F:\coding\AI\hf-cache")`，
因此**不需要**設定全域環境變數；只有自己另外寫腳本或手動下載時才需要：

```bat
set HF_HOME=F:\coding\AI\hf-cache
%PY% -c "from huggingface_hub import snapshot_download; print(snapshot_download('Qwen/Qwen3-Embedding-0.6B')); print(snapshot_download('nvidia/Nemotron-3.5-Embed-1B-BF16'))"
```

`embed.py` 第一次執行某個模型時也會自動下載到同一個快取。

磁碟用量（2026-11-01）：venv 約 3.4 GB、HF 快取約 4.1 GB（兩個模型）、uv 快取另計。

---

## 2. 模型

| 代號（`--model`） | Hugging Face repo | 授權 | 維度 | 上下文 | Pooling | 權重大小 | revision |
|---|---|---|---|---|---|---|---|
| `qwen3-0.6b` | `Qwen/Qwen3-Embedding-0.6B` | Apache-2.0 | 1024（MRL 可取 32～1024） | 32k tokens | last-token | 1.12 GiB | `97b0c614be4d77ee51c0cef4e5f07c00f9eb65b3` |
| `nemotron-1b` | `nvidia/Nemotron-3.5-Embed-1B-BF16` | OpenMDW-1.1 | 2048（可截到 1024 / 512） | 32k tokens | mean | 2.92 GiB | `e24ca1e346bcc53572bd7bdc02b3e8ebf66c197c` |
| `qwen3-4b`（備案，未下載） | `Qwen/Qwen3-Embedding-4B` | Apache-2.0 | 2560（MRL 32～2560） | 32k tokens | last-token | 約 8 GB | — |

授權連結：
- Apache-2.0：<https://www.apache.org/licenses/LICENSE-2.0>（HF 模型頁標示 `apache-2.0`）
- OpenMDW-1.1：<https://openmdw.ai/license/1-1/>（Nemotron 底模 Ministral-3 另適用 Apache-2.0）

兩個 repo 都**沒有 gate**（HF API `gated: false`），不需登入或同意條款即可下載，所以第二個模型依原計畫採用 Nemotron；
`qwen3-4b` 只是登錄在 registry 裡的備案，第一次執行時會自動下載。

### 2.1 Qwen/Qwen3-Embedding-0.6B（依模型卡）

- tokenizer 以 `padding_side='left'` 載入；pooling 取最後一個 token（模型卡的 `last_token_pool`）；輸出 L2 正規化。
- tokenizer 會自動在每筆輸入結尾加上 `<|endoftext|>`（id 151643），last-token pooling 讀的就是這個位置。
- **問題（query）要加任務指令，文件（passage）不加任何前綴。** 本工具使用的指令字串（與模型內建
  `config_sentence_transformers.json` 的 `prompts["query"]` 完全相同，注意 `Query:` 後面**沒有空格**）：

  ```
  Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery:{問題原文}
  ```

- 模型卡的 sentence-transformers 寫法為 `model.encode(queries, prompt_name="query")`、`model.encode(documents)`；
  本工具改用 transformers 直接呼叫（與模型卡的 transformers 範例相同），並已驗證兩條路徑向量一致（cosine ≥ 0.998，差異來自 bf16）。
- Matryoshka：`--dim N`（32～1024）取前 N 維後重新正規化。

### 2.2 nvidia/Nemotron-3.5-Embed-1B-BF16（依模型卡）

- 2026-10-20 發佈；1.55B 參數，架構 `Mistral3Model`（Pixtral 視覺編碼器 + `Ministral3` 語言模型，語言模型來自 Nemotron-3-Embed-1B）。
  本專案只用文字輸入，視覺編碼器會載入但不會執行。另有 NVFP4 量化版 `nvidia/Nemotron-3.5-Embed-1B-NVFP4`，本專案採 BF16 版。
- 不需要 `trust_remote_code`（模型卡與本工具都沒有使用）。
- 前綴透過 chat template 的 **system 訊息**給定，文字放在 user 訊息；渲染結果就是：

  ```
  query: {問題原文}
  passage: {文件原文}
  ```

  （前綴後接一個空格；使用者文字中的 `[` 與 `<` 後面會被模板插入 U+200C；**不加 BOS/EOS**。
  sentence-transformers 版的 `encode_query` / `encode_document` 使用相同的 `"query: "` / `"passage: "` 前綴。）
- Pooling：以 attention mask 加權的平均（mean pooling），再 L2 正規化。
- 維度 2048；模型卡說明可「從尾端截斷」保留前 1024 或 512 維，截斷後必須重新正規化（`--dim 1024`）。
- 模型卡指定 `transformers==5.20.0`、`attn_implementation="flash_attention_2"`；Windows 上沒有 flash-attn wheel，本工具改用 `sdpa`（PyTorch 內建）。
- 模型設定 `is_causal: false`（雙向注意力）。transformers 5.20 會透過 forward kwargs 把這個設定傳到 attention，
  但 attention 模組本身仍寫死 `is_causal=True`；`embed.py` 載入後會把這些模組的 `is_causal` 設為 `False`（belt-and-braces），
  並在每次啟動時做「單筆 vs. 批次（含 padding）」一致性自我檢查（實測 cosine 0.99998）。
- 本工具的批次 tokenization 會在啟動時與模型卡的參考路徑 `processor.apply_chat_template(..., tokenize=True)` 逐 token 比對校正
  （結果：`add_special_tokens=False`，輸入不含 BOS），確保和模型卡作法一致。

---

## 3. `embed.py` 用法

一律用 venv 的 python 執行：

```bat
set PY=F:\coding\AI\Qsql\eval\.venv\Scripts\python.exe
set EMBED=F:\coding\AI\Qsql\eval\tools\embed.py
```

### 3.1 輸入格式

JSONL，每行一個物件。預設 id 欄位 `passage_id`、文字欄位 `text`，可用 `--id-field` / `--text-field` 改。
`--kind query` 時只差在套用模型的問題指令／前綴。

```jsonl
{"passage_id": "p000001", "text": "依據勞工退休金條例……"}
```

### 3.2 段落（passage）

```bat
%PY% %EMBED% --model qwen3-0.6b --kind passage ^
    --input F:\coding\AI\Qsql\eval\qsql-zhtw-eval\passages.jsonl ^
    --output F:\coding\AI\Qsql\eval\qsql-zhtw-eval\vec\passages_qwen3-0.6b.npy

%PY% %EMBED% --model nemotron-1b --kind passage ^
    --input F:\coding\AI\Qsql\eval\qsql-zhtw-eval\passages.jsonl ^
    --output F:\coding\AI\Qsql\eval\qsql-zhtw-eval\vec\passages_nemotron-1b.npy

:: Nemotron 截到 1024 維（與 Qwen 同維度，便於比較）
%PY% %EMBED% --model nemotron-1b --kind passage --dim 1024 ^
    --input ...\passages.jsonl --output ...\vec\passages_nemotron-1b_d1024.npy
```

### 3.3 問題（query）

```bat
%PY% %EMBED% --model qwen3-0.6b --kind query --id-field qid ^
    --input F:\coding\AI\Qsql\eval\qsql-zhtw-eval\queries.jsonl ^
    --output F:\coding\AI\Qsql\eval\qsql-zhtw-eval\vec\queries_qwen3-0.6b.npy

%PY% %EMBED% --model nemotron-1b --kind query --id-field qid ^
    --input F:\coding\AI\Qsql\eval\qsql-zhtw-eval\queries.jsonl ^
    --output F:\coding\AI\Qsql\eval\qsql-zhtw-eval\vec\queries_nemotron-1b.npy
```

> 段落與問題必須用**同一個模型、同一個 `--dim`**，向量才能互相比對。同一時間只跑一個工作，兩個工作同時搶 GPU 會拖慢彼此。

### 3.4 輸出檔案

以 `--output X.npy` 為例（`.npy` 副檔名會先去掉再加後綴）：

| 檔案 | 內容 |
|---|---|
| `X.npy` | `float32`、shape `(N, dim)`、每列 L2 正規化、**順序與輸入相同** |
| `X.ids.txt` | 每行一個 id，順序與 `X.npy` 相同 |
| `X.meta.json` | 模型 repo、revision、dim、kind、實際使用的指令字串、max_length、截斷筆數、耗時、rows/s、峰值 VRAM、torch / transformers 版本、GPU 名稱等 |
| `X.partNNNN.npy` + `X.partNNNN.meta.json` | 每 10,000 列一個分片（`--shard-size` 可調），供 `--resume` 使用；全部完成後可自行刪除或加 `--cleanup-shards` |

### 3.5 參數

| 參數 | 預設 | 說明 |
|---|---|---|
| `--model {qwen3-0.6b, nemotron-1b, qwen3-4b}` | 必填 | registry 代號 |
| `--input` / `--output` | 必填 | JSONL 輸入、`.npy` 輸出 |
| `--id-field` / `--text-field` | `passage_id` / `text` | 欄位名稱 |
| `--kind {passage, query}` | 必填 | query 才套用指令／前綴 |
| `--dim N` | 原生維度 | Matryoshka／截斷後重新正規化 |
| `--batch-size` | 64 | 每批筆數（分片內先依 token 長度由長到短排序，輸出會還原成輸入順序） |
| `--max-length` | 512 | 每筆最大 token 數（含前綴與特殊 token）；超過者截斷，`meta.json` 的 `truncated` 會記錄筆數 |
| `--limit N` | 無 | 只處理前 N 列（測試用） |
| `--resume` | 關 | 跳過已完成且校驗通過的分片（檢查筆數、dim、模型、kind、max_length 與 id 的 SHA-1） |
| `--shard-size` | 10000 | 分片大小 |
| `--device` | `cuda` | **CUDA 不可用時直接以錯誤結束（exit code 2），不會偷偷改用 CPU**；要用 CPU 必須明確給 `--device cpu` |
| `--dtype {bf16, fp16, fp32}` | CUDA 用 bf16、CPU 用 fp32 | 計算精度 |
| `--attn` | `sdpa` | attention 實作（`eager`、`flash_attention_2` 需自行安裝） |
| `--log-every` | 15 | 幾秒印一次進度（rows/s、ETA、峰值 VRAM） |
| `--no-self-test` | 關 | 跳過啟動時的單筆 vs. 批次一致性檢查 |
| `--cleanup-shards` | 關 | 組合完成後刪除分片檔 |

### 3.6 中斷後續跑（`--resume`）

分片檔以「先寫暫存檔再 rename」方式寫入，所以當機只會遺失正在計算的那個分片。
重新執行同樣的指令並加上 `--resume` 即可：已完成的分片會直接重用（不需載入模型就能組合），
只重算缺少或校驗不符的分片。驗證時重算分片與原本輸出逐位元相同（`np.array_equal`）。

---

## 4. 驗證結果（2026-11-01，RTX 3090）

測試資料放在對話暫存區（不在專案內）：30 段主題互異的 zh-TW 段落（勞工退休金、颱風假、健保費、所得稅申報、台積電、高鐵時刻、
Python pandas、台北捷運、統一發票、機車考照……）與 6 個各自明顯對應某一段落的問題。

### 4.1 檢索命中（top-1）

| 模型 | 命中 | top-1 與 top-2 cosine 差距（最小／平均） |
|---|---|---|
| qwen3-0.6b | **6 / 6** | 0.275 / 0.438 |
| nemotron-1b | **6 / 6** | 0.316 / 0.413 |

與模型卡的 sentence-transformers 路徑交叉比對（同一批文字）：qwen3-0.6b cosine 最小 0.998、nemotron-1b 最小 0.998（差異為 bf16 數值雜訊），
sentence-transformers 路徑同樣 6/6。

### 4.2 吞吐量（`--batch-size 64 --max-length 512`、bf16、sdpa，2,000 筆）

「rows/s」為 GPU 批次迴圈的速率（不含約 10 秒的模型載入與自我檢查）；峰值 VRAM 為 `torch.cuda.max_memory_allocated`（含模型權重）。

| 模型 | 輸入 | 平均 token 數 | rows/s | 峰值 VRAM | 推估 300,000 段落 | 推估 40,000 問題 |
|---|---|---|---|---|---|---|
| qwen3-0.6b | 短段落 | 124 | 283 | 2.36 GiB | 約 18 分 | — |
| qwen3-0.6b | 長段落 | 316 | 114 | 4.12 GiB | 約 44 分 | — |
| qwen3-0.6b | 問題 | 43 | 688 | 1.51 GiB | — | 約 1 分 |
| nemotron-1b | 短段落 | 149 | 190 | 3.42 GiB | 約 26 分 | — |
| nemotron-1b | 長段落 | 384 | 75 | 4.25 GiB | 約 67 分 | — |
| nemotron-1b | 問題 | 30 | 829 | 3.01 GiB | — | 約 1 分 |

結論：兩個模型各跑一次 30 萬段落，依語料實際長度約需 20 分鐘～1 小時多；4 萬個問題各約 1 分鐘。
VRAM 用量遠低於 24 GB，長段落可以把 `--batch-size` 調到 128～256 再試試看是否更快。

### 4.3 其他檢查

- `--dim 1024`（nemotron-1b）：輸出 shape `(N, 1024)`、每列 norm = 1（誤差 1.2e-7）；與「取完整 2048 維輸出前 1024 維再正規化」一致（cosine ≥ 0.99996）。
- `--dim 256`（qwen3-0.6b）：shape `(N, 256)`、norm = 1。
- `--resume`：(a) 4 個分片刪掉最終 `.npy` 與其中 1 個分片後續跑，重用 3 個、重算 1 個，結果與原輸出逐位元相同；
  (b) 刪掉最終 `.npy` 只留分片後續跑，直接重用分片組合（不載入模型），結果相同；
  (c) 用不同輸入檔配同一個輸出路徑時，分片因 id SHA-1 不符而被拒絕重用、重新計算。
- 啟動自我檢查：單筆 vs. 批次（含 padding）cosine，qwen3-0.6b 0.9998、nemotron-1b 0.99998。

---

## 5. 已知注意事項

1. **Gate／授權**：兩個 repo 都不需登入。Nemotron 採 OpenMDW-1.1（允許商業與非商業使用），Qwen3-Embedding 採 Apache-2.0；
   釋出評測資料或向量時請一併標示模型與授權。
2. **截斷**：預設 `--max-length 512`，超過者從尾端截斷（Qwen 會保留結尾的 `<|endoftext|>`）。
   先看 `meta.json` 的 `truncated` 與分片 meta 的 `max_tokens` / `mean_tokens`；若語料較長可加大 `--max-length`（最多 32768），
   但吞吐量會下降、VRAM 會上升。中文約 1 字 ≈ 1 token（Qwen）～ 1.2 token（Nemotron）。
3. **吞吐量與長度成反比**：上表短段落與長段落相差約 2.5 倍，推估時間請用真實語料的平均 token 數對照。
4. **bf16 數值雜訊**：同一段文字在不同 batch 組成（padding 長度不同）下向量會有約 1e-3 的差異（cosine ≥ 0.9997）；
   這是 bf16 的正常現象。固定 `--batch-size` 與 `--shard-size` 時結果可完全重現（resume 重算的分片逐位元相同）。
5. **Nemotron 在 Windows**：模型卡只列 Linux，且建議 flash_attention_2；這裡以 `sdpa` 在 Windows 實測可用，
   並與 sentence-transformers 路徑交叉驗證一致。啟動時會出現
   `Unrecognized keys in rope_parameters for 'rope_type'='yarn': {'apply_yarn_scaling'}` 警告，無害。
6. **Nemotron 是多模態模型**：權重含 Pixtral 視覺編碼器（約 0.4B 參數），文字向量化不會用到，但會佔約 0.8 GiB VRAM 與載入時間。
7. **transformers 版本**：固定 5.20.0（Nemotron 模型卡指定；5.17～5.19 有已知問題）。升級前請重跑第 4 節的驗證。
8. **CUDA 不可用時**（例如驅動／torch 不符、`CUDA_VISIBLE_DEVICES=-1`）工具會直接報錯結束，不會改用 CPU；`--device cpu` 僅供除錯，速度極慢。
9. **主控台編碼**：`embed.py` 會把 stdout / stderr 設成 UTF-8，避免 cp950 主控台印中文 id 時出錯。
10. **不要在專案目錄放模型權重**：全部在 `F:\coding\AI\hf-cache`；快取使用 symlink，刪除 `hub\models--…` 目錄即可釋放空間。
