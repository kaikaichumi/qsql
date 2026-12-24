# Qsql 在 macOS 上的問題：進度與接手說明

寫於 2026-12-23，對應 `main` 的提交 `08069ec`。文中的行號都是這個提交的。

**2026-12-24 補記。** 在 Apple 晶片的 macOS 26.6.2 上把第五節的題目做完了，並依結果改了鎖。第三節的 7 個測試、引擎與 server 的全部測試、Python 3.9 與 3.13、`flows/processes.py`（`BAD: []`），以及和 0.13.0 互相排斥，都通過了。下面各節仍是當時的紀錄。

同日的測試結果：

| 項目 | 結果 |
|---|---|
| 這台 Mac（Apple 晶片，macOS 26.6.2）：第三節的 7 個測試 | 通過 |
| 這台 Mac：`cargo test --release -p qsql-core -p qsql-server` | 通過 |
| 這台 Mac：Python 3.9 與 3.13 的 `pytest` | 通過 |
| 這台 Mac：`flows/processes.py` | `BAD: []` |
| 這台 Mac：和 0.13.0 互相排斥；兩個唯讀行程可共用；`kill -9` 之後另一行程可寫 | 通過 |
| CI `51395108047`（`865ba0d`）：Linux、Windows、macOS arm64、macOS Intel 的引擎測試 | 通過 |
| CI `51395108047`：Linux、Windows、macOS arm64 的 wheel 與 Python 測試 | 通過 |
| CI `51395108047`：macOS x86_64 的 wheel | 取消。排隊約 15 分鐘，沒有拿到執行機 |
| CI `51398611282`（`b50f558`）：Linux、Windows、macOS Intel 的引擎測試 | 通過 |
| CI `51398611282`：Linux、Windows、macOS arm64、macOS x86_64 的 wheel 與 Python 測試 | 通過 |
| CI `51398611282`：macOS arm64 的引擎測試 | 取消。排隊約 15 分鐘，沒有拿到執行機。同一工作在 `865ba0d` 上通過；`b50f558` 只改了文件 |

第一次 CI（`51389601915`，`0482f08`）裡，`engine tests (ubuntu-latest)` 失敗在 `a_session_that_keeps_asking_keeps_its_transaction`，錯誤是 `Connection refused`。那個測試等到埠上有連線就當作自己的伺服器起來了。後來 session、vacuum、budget 三組測試改成等伺服器印出 `qsql-server listening on`。

第五節在這台機器上的答案：

1. 同一個描述元拿了 `flock` 共享鎖之後，`F_GETLK` 問寫入鎖會回報被擋（`RDLCK`，`pid=-1`）；問讀取鎖不會。
2. 行程甲持有某個位元組的寫入鎖時，行程乙的 `flock` 共享與獨占都會失敗。甲只持有讀取鎖時，乙的 `flock` 共享成功、獨占失敗。
3. 行程甲持有整檔 `flock` 共享鎖時，行程乙對某個位元組拿寫入鎖會失敗，拿讀取鎖會成功。
4. 同一個行程：描述元 A 持有 `flock` 共享鎖，經由描述元 B 拿寫入鎖會失敗，拿讀取鎖會成功。
5. `F_GETLK` 回報的是 `flock` 時，`l_pid` 是 -1。傳統 `fcntl` 鎖回報的是持有者的行程編號。
6. 傳統 `fcntl` 鎖：再開一個描述元然後關掉，鎖就沒了。
7. open file description 鎖可用（`F_OFD_SETLK = 90`）。同一行程的兩個描述元會互相衝突；關掉另一個描述元不會掉鎖；它和 `flock`、和傳統 `fcntl` 鎖都互相衝突。
8. 位移 `1 << 62` 之後的位元組鎖在這台機器的檔案系統上有效。
9. `shm_open` 可用。名稱 `/qsql-` 加 16 個十六進位字元可以。`fchmod` 對共享記憶體回 `EINVAL`（現行程式本來就不看這個回傳值）。物件的長度只能設定一次；第一次 `ftruncate` 成 `Block` 的大小會成功。

改法是方向一與方向二一起用：macOS 的位元組鎖改成 open file description 鎖；共用開檔不再拿 `flock` 看一眼，改 `F_GETLK` 問位元組 6；唯讀開檔仍持有整檔 `flock` 共享鎖，不再用 `F_GETLK` 問 `PRESENT`（那會看見自己的 `flock`）。

這份文件給在 macOS 環境接手的人（或代理）看。開發機是 Windows，沒辦法編譯或執行 macOS 的程式，所以到目前為止 macOS 的一切都只能從 GitHub 的 CI 看結果。

## 一、一句話

0.14.0（未發布）新增的「多個行程共用一個檔案」和「唯讀開啟」在 macOS 上不能用。Linux 與 Windows 正常。要在一台真的 Mac 上查清楚 macOS 檔案鎖的行為，然後改 `engine/crates/qsql-core/src/store/io.rs` 與 `coord.rs` 裡 macOS 的部分。

## 二、目前進度

### 版本與提交

| 項目 | 狀態 |
|---|---|
| 已發布 | 0.13.0（PyPI 套件名稱 `qsql-db`，GitHub release `v0.13.0`） |
| 倉庫裡的版本 | 0.14.0，**未發布**，沒有推任何標籤 |
| `main` 最新提交 | `08069ec` |

近期提交（新到舊）：

| 提交 | 內容 |
|---|---|
| `08069ec` | CI 增加 Intel 的 macOS 執行機（`macos-15-intel`），x86_64 的 wheel 也在上面測試 |
| `9e45a5c` | CI 的 macOS 執行機由 `macos-latest` 改為 `macos-15` |
| `b4520a4` | 第一次 CI 找到的問題：macOS 編譯錯誤、時區、負零 |
| `4391551` | SQLAlchemy 與 pandas 可以透過 `qsql.dbapi2` 使用 |
| `8e089ee` | 查詢結果比照 SQLite、多行程共用檔案、`sqlite3` 相容介面 |

### CI（`.github/workflows/wheels.yml`）在 `08069ec` 的結果

| 工作 | 結果 |
|---|---|
| 引擎測試：Linux x86_64、Linux arm64、Windows | 通過 |
| wheel 與 Python 測試：Linux x86_64、Linux arm64、Windows | 通過 |
| 原始碼套件 | 通過 |
| 引擎測試：macOS Intel（`macos-15-intel`） | **失敗**（見第三節） |
| wheel 與 Python 測試：macOS x86_64（`macos-15-intel`） | **失敗**（見第三節） |
| 引擎測試、wheel：macOS arm64（`macos-15`） | 沒有執行。GitHub 的 arm64 macOS 執行機排不到，兩天內六次都在排隊 15 分鐘後被取消 |

macOS 上**通過**的部分：引擎的單元測試 101 個、`tests/ann.rs` 6 個、Python 3.9 的測試 100 個。
macOS 上**沒有執行到**的部分：`tests/copies_and_read_only.rs` 之後的所有測試檔（`cargo test` 在第一個失敗的測試檔就停了），包含 `tests/processes.rs`；Python 3.13 的那一輪。所以修好眼前這兩個問題之後，後面可能還有別的。

### `ROADMAP.md` 還沒勾的項目

- 沒有索引的資料表大量寫入比 SQLite 慢約 2.4 倍（要改交易的暫存結構，這一版先不動）。
- 發布與否，由專案擁有者決定。

### 和 SQLite 相比已知還缺的

- macOS：本文件的問題。
- 大量寫入：沒有索引時慢約 2.4 倍；兩個索引時依資料而定，從快一些到慢 1.6 倍。
- 載入時的記憶體用量比 SQLite 高。
- C 與 Node.js 的套件只能從原始碼建置。
- 沒有 `ATTACH`、虛擬資料表、可載入的擴充。
- 與 SQLite 的 5 個已知查詢差異（`engine/crates/qsql-core/tests/sql_golden.rs` 的最後一行會數）。
- `REAL` 欄位只有一個零（較新的 SQLite 會保留 `-0.0`）。

## 三、macOS 上失敗的測試

### 引擎（`cargo test --release -p qsql-core -p qsql-server`）

`tests/copies_and_read_only.rs`，4 個裡 2 個失敗：

- `a_file_opened_read_only_is_read_and_never_written`：第 53 行 `FileIo::open_read_only(path).unwrap()` 得到 `WouldBlock`，訊息是「… is already open, in another process or by another Database object of this one …」。這時沒有任何人開著那個檔案。
- `a_reader_waits_for_no_writer_and_a_writer_shuts_out_readers`：第 80 行，同一個呼叫、同一個錯誤，發生在寫入的那個 `Database` 已經 `drop` 之後。

### Python（wheel 裝進乾淨環境後跑 `pytest`，Python 3.9）

5 個失敗，都在 `engine/crates/qsql-py/tests/`：

- `test_dbapi2.py::test_a_second_process_shares_the_file_and_waits_for_its_transaction`：第二個行程開檔得到「database is locked (… is open in another process)」。
- `test_dbapi2.py::test_read_only_reads_and_refuses_every_write`
- `test_dbapi2.py::test_a_file_opened_read_only_is_never_written_even_with_a_log_to_replay`
- `test_dbapi2.py::test_qsql_connect_in_memory_and_read_only`
- `test_docs.py::test_the_examples_of_a_document_run_as_shown[sqlite3.md]`：`docs/sqlite3.md` 第 177 行的範例，第二個行程開檔被拒絕。

## 四、原因

### 鎖的設計（各平台共通）

細節在 `engine/crates/qsql-core/src/store/coord.rs` 開頭與 `src/db/share.rs` 開頭的說明。摘要：

- 行程之間用檔案上的**單一位元組鎖**協調，位元組在 `BASE = 1 << 62` 之後，遠超過檔案結尾。`INIT`（開檔與關檔期間獨占）、`PRESENT`（每個開著檔案的行程共享持有；能獨占拿到就代表「只有我」）、`TXN`、`COMMIT`、`REPLICA`、`READER`（唯讀開檔的行程共享持有）、每個行程一個 `SLOT`（獨占，行程死了就放開）。
- 另有一小塊共享記憶體（POSIX `shm_open`，名稱由檔案的裝置與 inode 算出）。
- **整個檔案的鎖**（`flock`）用來和只給一個行程開檔的版本互斥：0.13.0 以及這一版不共用時的開檔（`FileIo::open` / `FileIo::create`，`io.rs` 第 70–81 行的 `claim`）都拿整檔獨占鎖。共用的開檔者拿整檔共享鎖，唯讀的也是。

三種開檔方式在 Unix 上做的事：

| 開檔方式 | 程式位置 | 做的事 |
|---|---|---|
| 獨占（0.13.0、不共用時） | `io.rs` `claim` | `flock` 獨占 |
| 共用（預設） | `io.rs` `FileIo::shared`（第 133–150 行）、`coord.rs` `OsCoord`、`share.rs` `Share::join` | `flock` 共享（**macOS 上拿到後立刻放掉，只是看一眼**）；之後全靠位元組鎖。`join` 會試著獨占 `READER`，拿不到就代表有唯讀的行程在 |
| 唯讀 | `io.rs` `FileIo::open_read_only`（第 162–182 行）、`coord.rs` `hold_reader`（第 805–837 行） | `flock` 共享並持有；共享鎖 `READER`；用 `F_GETLK` 問「`PRESENT` 上拿得到寫入鎖嗎」，拿不到就代表有共用的行程在 |

位元組鎖在 Linux 用 open file description 鎖（`F_OFD_SETLK`，屬於描述元，不屬於行程）；在 macOS 用傳統的 `F_SETLK`（屬於行程）。`coord.rs` 第 735、752–755、819–822 行是分岔的地方。

### 為什麼在 macOS 壞掉

在 Linux，`flock` 的鎖和 `fcntl` 的位元組鎖互不相干。在 macOS（BSD 系），兩者在同一份鎖清單裡，**擁有者不同就會互相衝突**；`flock` 的擁有者是那個開啟的檔案，`fcntl` 傳統鎖的擁有者是行程。

由此推得的兩個失敗（由 CI 的錯誤訊息與程式路徑推論，還沒有在 Mac 上直接觀察過）：

1. **唯讀開檔**：`open_read_only` 先在自己的描述元上拿了整檔的 `flock` 共享鎖，接著 `hold_reader` 用 `F_GETLK` 問 `PRESENT` 上能不能拿寫入鎖。回答是「不能」，擋住它的就是自己剛拿的那把 `flock`（擁有者是檔案，而發問的是行程）。於是回報「已被開啟」。
2. **第二個行程共用開檔**：`FileIo::shared` 試拿整檔 `flock` 共享鎖來「看一眼」。第一個行程持有獨占的位元組鎖（它的 `SLOT`，從開檔到關檔一直持有），和這把 `flock` 衝突，於是回報「已被開啟」。

`io.rs` 第 143–145 行的註解顯示當初知道「整檔的鎖可能和位元組鎖衝突」，所以拿到後就放掉；但沒有想到「看一眼」這個動作本身就會被擋，也沒有處理唯讀那一邊。

### 還有一個沒發作、但在 macOS 上要一起處理的風險

傳統 `fcntl` 鎖屬於行程，而且**行程關掉那個檔案的任何一個描述元，它在這個檔案上的所有鎖都會被放掉**。`OsCoord` 的說明寫了這件事（描述元留到資料庫關閉），但下面這些路徑會在同一個行程裡再開、再關同一個檔案：

- `OsCoord::open`（`coord.rs` 第 704–711 行）先開檔，才檢查這個行程是不是已經開過（`claim`），失敗就把剛開的描述元關掉。
- 同一個行程裡對已經共用開啟的檔案再呼叫 `FileIo::open_read_only` 或 `FileIo::open`，失敗時也會關掉描述元。
- 一個共用開檔者其實有兩個描述元（`FileIo` 的和 `OsCoord` 的），關閉時的先後順序。

在 macOS 上這些都可能讓第一個連線悄悄失去所有的鎖。使用者自己在同一個行程裡開關那個檔案（例如複製檔案）也會，這一點 SQLite 也有，只能寫進文件。

## 五、在 Mac 上要先查清楚的事

改之前先確認下面每一題在實機上的答案，並記下 macOS 版本。前三題是目前的推論，後面是決定改法要用的。

1. 同一個行程，描述元 A 拿 `flock` 共享鎖後，在 A 上用 `F_GETLK` 問某個位元組的寫入鎖，會不會回報被擋？問讀取鎖呢？
2. 行程甲持有某個位元組的 `fcntl` 寫入鎖時，行程乙的 `flock` 共享（不等待）會不會失敗？甲只持有讀取鎖時，乙的 `flock` 共享、獨占各如何？
3. 行程甲持有整檔 `flock` 共享鎖時，行程乙對某個位元組拿 `fcntl` 寫入鎖會不會失敗？讀取鎖呢？
4. 同一個行程：描述元 A 持有 `flock` 共享鎖，經由描述元 B 拿某個位元組的 `fcntl` 寫入鎖，會不會失敗？
5. `F_GETLK` 回報的是 `flock` 的鎖時，`l_pid` 是什麼（是不是 -1）？能不能藉此分辨擋路的是 `flock` 還是位元組鎖？
6. 行程經由描述元 A 持有 `fcntl` 鎖，再開一個描述元 B 然後關掉，鎖是不是就沒了？
7. macOS 有沒有 open file description 鎖？Rust 的 `libc` 0.2.191 為 Apple 定義了 `F_OFD_SETLK = 90`、`F_OFD_SETLKW = 91`、`F_OFD_GETLK = 92`，但我沒有實際呼叫過。如果能用：同一行程的兩個描述元會不會互相衝突？關掉另一個描述元會不會掉鎖？它和同一個描述元上的 `flock` 是衝突、合併還是互相覆蓋？和別的行程的 `flock`、傳統 `fcntl` 鎖各如何？
8. 位移 `1 << 62` 之後的位元組鎖在 APFS 上是否如預期（`coord.rs` 的測試 `os_locks_beyond_the_end_of_the_file` 目前只在 Windows 與 Linux 編譯）。
9. `shm_open`：行程全部結束後物件還在不在、`fchmod` 是否成功、名稱長度（目前是 `/qsql-` 加 16 個十六進位字元）。第一個行程的開檔在 CI 上是成功的，所以基本路徑可用。

附錄有一支探測用的 Python 草稿可以當起點。

## 六、可能的改法

兩個方向，要等第五節有答案才能定。不論哪一個，改動都應該只落在 `#[cfg(target_os = "macos")]`（或「非 Linux 的 Unix」）之下，Linux 與 Windows 的行為不能變，檔案格式不能變。

### 方向一：改動最小，沿用傳統鎖

- **唯讀開檔**：在 macOS 只持有整檔 `flock` 共享鎖，不做 `hold_reader` 的位元組鎖與查詢。理由：共用的行程從拿 `INIT` 到關檔一直持有至少一把獨占的位元組鎖（先是 `INIT`，之後是 `SLOT`），所以有共用行程在時，唯讀者的 `flock` 共享就拿不到；反過來唯讀者持有 `flock` 時，共用行程連 `INIT` 都拿不到。
- **共用開檔的「看一眼」**：不用 `flock`，改用 `F_GETLK` 去問一個從來沒有人上鎖的位元組（6 到 63 目前沒用到）。在那個位元組上會擋路的只有整檔的 `flock`，也就是舊版本、獨占開檔者、唯讀者。
- 要確認的後果：唯讀者在時，共用行程是立刻被拒絕還是等到 `busy_timeout`（`share::Init::take`）才失敗，以及錯誤訊息。
- 第四節最後那個「關描述元就掉鎖」的風險要另外處理：在開任何描述元之前先用 `stat` 的裝置與 inode 查這個行程是否已經開著它。

### 方向二：macOS 也用 open file description 鎖

如果第 7 題的答案是可用而且和 `flock` 的互動說得清楚，位元組鎖就和 Linux 一樣屬於描述元，「關描述元就掉鎖」的風險大半消失。但它和 `flock` 很可能是同一類擁有者，互動方式必須實測，不能假設。

### 相容性要求（兩個方向都要滿足）

- 0.13.0 開著檔案時，這一版開不了；這一版開著時，0.13.0 開不了。0.13.0 在 Unix 上拿的是整檔 `flock` 獨占鎖。PyPI 上有 0.13.0 的 macOS wheel，可以裝在另一個虛擬環境裡對測。
- 唯讀者之間可以同時開；有唯讀者時沒有人能寫；有寫入者時唯讀開不了。
- 同一個行程第二次開同一個檔案得到 `BusyError`，而且第一個連線之後照常運作。
- 行程被 `kill -9` 之後，其他行程立刻能繼續，沒有殘留的鎖檔。

## 七、在 Mac 上的操作

### 需要的工具

Rust（stable）、Python 3.9 以上、`maturin`、`uv`（CI 用它建立乾淨的測試環境）。

### 取得原始碼

倉庫是公開的：`https://github.com/kaikaichumi/qsql`，分支 `main`。

### 重現與驗證的指令

下面標「CI」的是 CI 在 Linux、Windows、macOS 上實際執行的指令；標「未執行」的是我沒有執行過的寫法，照 cargo 與 pytest 的一般用法寫的。

在 `engine/` 目錄下：

```bash
# CI：引擎的全部測試（第一個失敗的測試檔之後就停）
cargo test --release -p qsql-core -p qsql-server

# CI 的失敗訊息給的重跑方式：只跑唯讀與複製的測試
cargo test --release -p qsql-core --test copies_and_read_only

# 未執行：多行程的測試檔；以及失敗後繼續跑完其餘測試檔
cargo test --release -p qsql-core --test processes
cargo test --release -p qsql-core -p qsql-server --no-fail-fast

# CI：不含 TLS 的建置
cargo build --release -p qsql-core --no-default-features

# CI：文件範例要用的伺服器
cargo build --release -p qsql-server
```

在倉庫根目錄下：

```bash
# CI：建 wheel（CI 透過 PyO3/maturin-action 執行同樣的參數）
maturin build --release --out dist -m engine/crates/qsql-py/Cargo.toml

# CI：把 wheel 裝進乾淨環境跑 Python 測試；CI 對 3.9 與 3.13 各跑一次，
# 3.13 那次多加 --with sqlalchemy==2.1.10 --with pandas==3.1.2
wheel=$(ls dist/*.whl)
uv run --isolated --no-project --python 3.13 --with "$wheel" --with pytest python -m pytest -q engine/crates/qsql-py/tests
```

多行程的整體流程另有一支腳本，只在 Windows 上跑過：

```bash
# 未在 macOS 執行：DIR 是一個還不存在的工作目錄；最後一行應該是 BAD: []
python -X utf8 .claude/skills/verify/flows/processes.py DIR 12 37
```

它會開第二個行程讀寫、讓寫入者互等、隨機殺掉寫入中的行程，最後檢查資料庫完好、目錄裡沒有多餘的檔案。裡面有些部分可能是照 Windows 寫的（例如殺行程的方式），在 Mac 上第一次跑要留意失敗是腳本的還是產品的。

### 完成的標準

1. 第三節列的 7 個測試在 macOS 上通過。
2. `cargo test --release -p qsql-core -p qsql-server` 在 macOS 上全部通過，包含之前沒執行到的 `processes`、`replica`、`threads`、`upgrade` 等測試檔。
3. Python 3.9 與 3.13 的 `pytest` 在 macOS 上通過。
4. `flows/processes.py` 在 macOS 上得到 `BAD: []`。
5. 第六節的相容性要求逐條實測過，包含和 0.13.0 的互斥。
6. Linux 與 Windows 的 CI 仍然全部通過。
7. `coord.rs` 裡 `os_locks_beyond_the_end_of_the_file` 之類只在 Windows 與 Linux 編譯的測試，能在 macOS 開啟的就開啟。
8. 文件跟著改：`docs/operations.md` 的平台表與限制、`ROADMAP.md` 第 113 行附近的 macOS 段落、`CHANGELOG.md`。如果 macOS 有 Linux 沒有的限制（例如同一行程自己開關那個檔案會掉鎖），要寫明。

### 交回的方式

- 改動請放在分支上，以 pull request 或 patch 交回，不要直接推 `main`，不要推 `v*` 標籤（標籤會觸發發布到 PyPI，同一個版本號不能上傳第二次）。
- 提交訊息的習慣：英文，第一行說這個改動讓什麼成立，內文說為什麼。
- 合併進 `main` 之前，專案擁有者會在 Windows 上照 `.claude/skills/verify/SKILL.md` 再驗一次。

## 八、CI 的操作

- 工作流程：`.github/workflows/wheels.yml`，名稱 `wheels`。推到 `main`、開 pull request、手動觸發（`workflow_dispatch`）都會跑；只有 `v*` 標籤會發布。
- macOS 目前用兩種執行機：`macos-15`（arm64，近來排不到）與 `macos-15-intel`（排得到）。
- wheel 的測試步驟用 `pytest -q`，所以 `tests/conftest.py` 印的那一行（Qsql 版本、SQLite 版本、時區）不會出現在 CI 的紀錄裡。
- 相關的 CI 執行編號：`51302963313`（`08069ec`，macOS Intel 失敗的那一次）、`51298583684`（`9e45a5c`）、`51069753081`（`b4520a4`）、`51389601915`（`0482f08`，修正後第一次 CI）、`51395108047`（`865ba0d`）、`51398611282`（`b50f558`）。

## 附錄：探測 macOS 鎖行為的 Python 草稿

**這支程式沒有在任何機器上執行過**（Windows 沒有 `fcntl` 模組），只確認過語法。`struct flock` 的欄位順序是照 macOS 的標頭寫的（`l_start`、`l_len`、`l_pid`、`l_type`、`l_whence`），在別的系統上不對。請把它當成起點，先核對再相信它印出來的東西。

```python
import fcntl, os, struct, sys, tempfile

BASE = 1 << 62
F_OFD_SETLK, F_OFD_GETLK = 90, 92          # 取自 Rust libc 0.2.191 的 Apple 定義，未實測
NAMES = {fcntl.F_RDLCK: "RDLCK", fcntl.F_WRLCK: "WRLCK", fcntl.F_UNLCK: "UNLCK"}


def pack(kind, byte):
    return struct.pack("qqihh", BASE + byte, 1, 0, kind, os.SEEK_SET)


def setlk(fd, kind, byte, cmd=fcntl.F_SETLK):
    try:
        fcntl.fcntl(fd, cmd, pack(kind, byte))
        return "ok"
    except OSError as e:
        return f"refused ({e.errno} {e.strerror})"


def getlk(fd, kind, byte, cmd=fcntl.F_GETLK):
    try:
        _, _, pid, got, _ = struct.unpack("qqihh", fcntl.fcntl(fd, cmd, pack(kind, byte)))
        return f"{NAMES.get(got, got)} pid={pid}"
    except OSError as e:
        return f"error ({e.errno} {e.strerror})"


def flock(fd, how):
    try:
        fcntl.flock(fd, how | fcntl.LOCK_NB)
        return "ok"
    except OSError as e:
        return f"refused ({e.errno} {e.strerror})"


def in_child(fn):
    r, w = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(r)
        os.write(w, str(fn()).encode())
        os._exit(0)
    os.close(w)
    out = os.read(r, 4096).decode()
    os.waitpid(pid, 0)
    os.close(r)
    return out


def fresh(path):
    return os.open(path, os.O_RDWR)


def main():
    print(sys.platform, os.uname().release)
    path = os.path.join(tempfile.mkdtemp(), "probe.bin")
    with open(path, "wb") as f:
        f.write(b"x" * 4096)

    a = fresh(path)
    print("Q1 own flock SH, then F_GETLK WRLCK on the same fd:", flock(a, fcntl.LOCK_SH), "/", getlk(a, fcntl.F_WRLCK, 1))
    print("Q1 ... F_GETLK RDLCK:", getlk(a, fcntl.F_RDLCK, 1))
    b = fresh(path)
    print("Q4 same process, flock SH on A, F_SETLK WRLCK through B:", setlk(b, fcntl.F_WRLCK, 7))
    print("Q3 other process, F_SETLK WRLCK / RDLCK while A holds flock SH:",
          in_child(lambda: (setlk(fresh(path), fcntl.F_WRLCK, 8), setlk(fresh(path), fcntl.F_RDLCK, 9))))
    print("Q5 other process asks F_GETLK WRLCK while A holds flock SH:", in_child(lambda: getlk(fresh(path), fcntl.F_WRLCK, 1)))
    os.close(a)
    os.close(b)

    a = fresh(path)
    print("Q2 hold F_SETLK WRLCK:", setlk(a, fcntl.F_WRLCK, 300))
    print("Q2 other process flock SH / EX:", in_child(lambda: (flock(fresh(path), fcntl.LOCK_SH), flock(fresh(path), fcntl.LOCK_EX))))
    print("Q2 now only RDLCK:", setlk(a, fcntl.F_RDLCK, 300))
    print("Q2 other process flock SH / EX:", in_child(lambda: (flock(fresh(path), fcntl.LOCK_SH), flock(fresh(path), fcntl.LOCK_EX))))
    print("Q6 before another fd is closed, other process F_SETLK WRLCK:", in_child(lambda: setlk(fresh(path), fcntl.F_WRLCK, 300)))
    os.close(fresh(path))
    print("Q6 after another fd was opened and closed here:", in_child(lambda: setlk(fresh(path), fcntl.F_WRLCK, 300)))
    os.close(a)

    a, b = fresh(path), fresh(path)
    print("Q7 F_OFD_SETLK WRLCK on A:", setlk(a, fcntl.F_WRLCK, 2, F_OFD_SETLK))
    print("Q7 same process, F_OFD_SETLK WRLCK on B:", setlk(b, fcntl.F_WRLCK, 2, F_OFD_SETLK))
    print("Q7 flock SH on A itself / on B:", flock(a, fcntl.LOCK_SH), "/", flock(b, fcntl.LOCK_SH))
    print("Q7 other process: F_SETLK RDLCK, F_OFD_GETLK WRLCK, flock SH:",
          in_child(lambda: (setlk(fresh(path), fcntl.F_RDLCK, 2), getlk(fresh(path), fcntl.F_WRLCK, 2, F_OFD_GETLK), flock(fresh(path), fcntl.LOCK_SH))))
    os.close(b)
    print("Q7 after B was closed, other process F_OFD_SETLK WRLCK:", in_child(lambda: setlk(fresh(path), fcntl.F_WRLCK, 2, F_OFD_SETLK)))
    os.close(a)


main()
```
