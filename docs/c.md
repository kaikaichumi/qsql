# C 介面

`qsql-c` 把引擎包成一個 C 函式庫：共用函式庫、靜態函式庫和一個標頭檔 `qsql.h`。其他語言（Go、Java、C#、Ruby、Zig……）可以透過它直接嵌入 Qsql，不必經過 [server 模式](server.md)；[Node.js 套件](node.md)就是建在它上面。

`engine/crates/qsql-c/include/qsql.h` 是完整的說明：每個函式做什麼、記憶體歸誰、哪些函式可以從哪個執行緒呼叫。這一頁是入門與重點。

## 取得函式庫

每個版本的 [GitHub release](https://github.com/kaikaichumi/qsql/releases) 都附有各平台編好的函式庫 `qsql-c-版本-平台.tar.gz`，解開後是 `include/qsql.h` 與 `lib/` 裡的共用函式庫和靜態函式庫：

| 檔名裡的平台 | 需要 |
|---|---|
| `linux-x86_64`、`linux-aarch64` | glibc 2.28 以上（Ubuntu 20.04、Debian 10、RHEL 8 起） |
| `windows-x64` | |
| `macos-arm64`、`macos-x86_64` | macOS 11 以上 |

每次發布前，這五種機器上都會用該系統的 C 編譯器，把介面的測試程式和這一頁的每個範例分別連結共用函式庫與靜態函式庫，再實際執行。

## 建置與連結

其他平台，或想用還沒發布的版本，從原始碼建置。在 `engine/` 目錄下：

```powershell
cargo build --release -p qsql-c
```

產生在 `engine/target/release/`（release 裡的檔案在 `lib/`，下面的指令把路徑換掉即可）：

| 平台 | 共用函式庫 | 靜態函式庫 |
|---|---|---|
| Windows | `qsql.dll`，連結時用 `qsql.dll.lib` | `qsql.lib` |
| Linux | `libqsql.so` | `libqsql.a` |
| macOS | `libqsql.dylib` | `libqsql.a` |

Windows（在 Visual Studio 的 Developer PowerShell 裡；原始碼裡有中文時要加 `/utf-8`）：

```powershell
cl /utf-8 /I engine\crates\qsql-c\include app.c engine\target\release\qsql.dll.lib
# 執行時 qsql.dll 要在 app.exe 旁邊或 PATH 上

# 靜態連結：定義 QSQL_STATIC，再加上 Rust 標準函式庫需要的系統函式庫
cl /utf-8 /DQSQL_STATIC /I engine\crates\qsql-c\include app.c engine\target\release\qsql.lib kernel32.lib bcrypt.lib advapi32.lib ntdll.lib userenv.lib ws2_32.lib dbghelp.lib synchronization.lib
```

Linux 與 macOS：

```bash
cc -I engine/crates/qsql-c/include app.c -L engine/target/release -lqsql -lpthread -Wl,-rpath,engine/target/release
```

靜態連結時，除了函式庫本身還要加上幾個系統函式庫。要加哪些由 Rust 編譯器決定，不同平台、不同版本的編譯器都不一樣：release 的壓縮檔裡，`lib/static-libs.txt` 列的就是那一份靜態函式庫需要的（發布前的測試就是照這份清單連結的）；自己建置時，`cargo rustc --release -p qsql-c --lib --crate-type staticlib -- --print native-static-libs` 會列出來。上面 Windows 那一行是 Rust 1.93 到 1.101 的清單。

## 第一個程式

```c
#include <stdio.h>
#include "qsql.h"

/* 執行到結束：成功是 QSQL_DONE，否則是錯誤碼 */
static int run(qsql_stmt *st) {
    int rc;
    while ((rc = qsql_step(st)) == QSQL_ROW) {}
    return rc;
}

int main(void) {
    qsql *db;
    char *err = NULL;
    if (qsql_open("notes.qsql", NULL, &db, &err) != QSQL_OK) {
        printf("開啟失敗：%s\n", err);
        qsql_free(err);
        return 1;
    }
    qsql_exec(db, "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, score REAL, emb VECTOR(2), tags JSON); "
                  "CREATE RETRIEVAL INDEX notes_ri ON notes (body)");

    qsql_stmt *ins;
    qsql_prepare(db, "INSERT INTO notes VALUES (?, ?, ?, ?, ?)", -1, &ins);
    const char *bodies[] = {"颱風來襲時停班停課的標準", "特別休假的天數依年資計算", "颱風假是否扣薪"};
    for (int i = 0; i < 3; i++) {
        float emb[2] = {(float)i, 1.0f};
        qsql_bind_int64(ins, 1, i + 1);
        qsql_bind_text(ins, 2, bodies[i], -1);
        qsql_bind_double(ins, 3, 0.5 * (i + 1));
        qsql_bind_vector(ins, 4, emb, 2);
        qsql_bind_json(ins, 5, "{\"dept\": \"hr\"}", -1);
        if (run(ins) != QSQL_DONE)
            printf("新增失敗：%s\n", qsql_errmsg(db));
        qsql_reset(ins);
    }
    qsql_finalize(ins);

    qsql_stmt *q;
    qsql_prepare(db, "SELECT id, body, score, emb, tags FROM notes WHERE score > ? ORDER BY id", -1, &q);
    qsql_bind_double(q, 1, 0.6);
    while (qsql_step(q) == QSQL_ROW) {
        size_t dim;
        const float *v = qsql_column_vector(q, 3, &dim);
        printf("%lld %s %.1f [%g, %g] %s\n", (long long)qsql_column_int64(q, 0), qsql_column_text(q, 1, NULL),
               qsql_column_double(q, 2), v[0], v[1], qsql_column_json(q, 4, NULL));
    }
    qsql_finalize(q);

    qsql_prepare(db, "SELECT id, score FROM retrieve(notes_ri, text => ?) LIMIT 5", -1, &q);
    qsql_bind_text(q, 1, "颱風", -1);
    while (qsql_step(q) == QSQL_ROW)
        printf("找到 %lld，分數 %.2f\n", (long long)qsql_column_int64(q, 0), qsql_column_double(q, 1));
    qsql_finalize(q);

    int rc = qsql_prepare(db, "SELEC 1", -1, &q);
    printf("%s: %s\n", qsql_errname(rc), qsql_errmsg(db));

    qsql_close(db);
    return 0;
}
```

```output
2 特別休假的天數依年資計算 1.0 [1, 1] {"dept":"hr"}
3 颱風假是否扣薪 1.5 [2, 1] {"dept":"hr"}
找到 3，分數 1.64
找到 1，分數 1.32
QSQL_ERROR: invalid input: sql: expected a statement (SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, PRAGMA, EXPLAIN, WHY NOT, PUT DOCUMENT, DELETE DOCUMENT, GRANT, REVOKE, SET, BEGIN, COMMIT, ROLLBACK, SAVEPOINT, CHECKPOINT, VACUUM) (at byte 0)
```

## 規則

**回傳碼。** 會失敗的函式回傳 `int`：成功是 `QSQL_OK`（`qsql_step` 是 `QSQL_ROW` 或 `QSQL_DONE`），失敗是錯誤碼，訊息用 `qsql_errmsg(db)` 讀；對敘述的呼叫也可以用 `qsql_stmt_errmsg(stmt)`。`qsql_errname(碼)` 回傳 `"QSQL_BUSY"` 這樣的名稱。

| 錯誤碼 | 什麼時候 |
|---|---|
| `QSQL_ERROR` | 敘述或輸入有問題：語法錯誤、沒有這張表、比較的型別不符、模型沒有註冊、文字不是 UTF-8、自訂函式回報錯誤 |
| `QSQL_CONSTRAINT` | 違反 PRIMARY KEY、UNIQUE、NOT NULL、CHECK 或 FOREIGN KEY，值存不進欄位的型別，或 trigger 的 `RAISE` |
| `QSQL_BUSY` | 別的 handle 或行程佔著寫入交易超過 `busy_timeout`，或檔案在網路磁碟上已被別的行程開啟 |
| `QSQL_TRANSACTION` | 沒有交易卻 `COMMIT`／`ROLLBACK`，或在交易裡又 `BEGIN`；沒有這個 savepoint |
| `QSQL_INTERRUPT` | 被 `qsql_interrupt` 停止 |
| `QSQL_STORAGE`、`QSQL_CORRUPT` | 檔案讀寫失敗；讀到的內容和寫進去的不一樣 |
| `QSQL_MISUSE` | 介面不允許的呼叫：NULL handle、敘述的資料庫已關閉、兩個執行緒同時用一個敘述、`QSQL_DONE` 之後沒有 `qsql_reset` 就再 `qsql_step`、`qsql_step` 之後才綁定參數、在自訂函式裡用執行它的 handle |
| `QSQL_RANGE` | 參數編號超出範圍 |
| `QSQL_INTERNAL` | Qsql 本身的缺陷。Rust 的 panic 在邊界上就被攔下，不會穿過 C 呼叫端 |

違反限制時，`qsql_extended_errcode(db)`（敘述是 `qsql_stmt_extended_errcode`）說明是哪一種：`QSQL_CONSTRAINT_UNIQUE`（PRIMARY KEY 或 UNIQUE）、`QSQL_CONSTRAINT_NOTNULL`、`QSQL_CONSTRAINT_CHECK`、`QSQL_CONSTRAINT_FOREIGNKEY`、`QSQL_CONSTRAINT_DATATYPE`（值存不進欄位的型別）。函式本身回傳的仍是 `QSQL_CONSTRAINT`，訊息是 SQLite 的文字，例如 `UNIQUE constraint failed: items.id`。

**記憶體歸誰。** 傳給 Qsql 的字串、BLOB、向量都會被複製，函式返回後呼叫端就可以釋放或改寫。Qsql 傳回的指標屬於 Qsql：欄位的值在同一個敘述下一次 `qsql_step`、`qsql_reset` 或 `qsql_finalize` 之前有效；錯誤訊息在同一個執行緒下一次呼叫同一個 handle 之前有效。只有 `qsql_open` 的錯誤訊息歸呼叫端，用 `qsql_free` 釋放（不是 C 的 `free`）。每個 handle 用 `qsql_close`、每個敘述用 `qsql_finalize` 各釋放一次。

**參數與欄位。** 參數從 1 開始編號，欄位從 0 開始。參數寫成 `?`、`?1`、`$1` 或 `:名稱`（`@名稱`、`$名稱`），一段文字只用一種寫法；每個參數都要在第一次 `qsql_step` 之前綁定。具名參數依第一次出現的順序編號，同一個名稱出現好幾次是同一個參數，`:a`、`@a`、`$a` 也是同一個；`qsql_bind_parameter_index(stmt, "a")` 查出編號。所有欄位都可以用 `qsql_column_json` 讀成 JSON 文字。

| SQL 型別 | 綁定 | 讀取 |
|---|---|---|
| `INTEGER` | `qsql_bind_int64` | `qsql_column_int64` |
| `REAL` | `qsql_bind_double` | `qsql_column_double` |
| `BOOLEAN` | `qsql_bind_bool` | `qsql_column_bool` |
| `TEXT` | `qsql_bind_text`（長度給 -1 表示到 NUL 為止） | `qsql_column_text`（可以順便取得長度；文字中間可以有 NUL） |
| `BLOB` | `qsql_bind_blob` | `qsql_column_blob` |
| `VECTOR` | `qsql_bind_vector`（float32） | `qsql_column_vector` |
| `JSON` | `qsql_bind_json`（JSON 文字） | `qsql_column_json` 或 `qsql_column_text` |
| `NULL` | `qsql_bind_null` | `qsql_column_type` 是 `QSQL_NULL` |

**整個結果一次算好。** 第一次 `qsql_step` 就執行整個敘述，結果放在敘述裡，之後的 `qsql_step` 只是往下一列移動，不再讀資料庫。所以結果很大時，記憶體用量和列數成正比；只要前幾列，請在 SQL 裡寫 `LIMIT`。

**寫入。** `INSERT`、`UPDATE`、`DELETE` 不回傳列，第一次 `qsql_step` 就是 `QSQL_DONE`（和 SQLite 一樣）；有 `RETURNING` 時回傳那些列。改了幾列、新增的最後一列的 row id：這個敘述的是 `qsql_stmt_changes`、`qsql_stmt_last_insert_rowid`，這個執行緒在這個 handle 上最近一次的是 `qsql_changes`、`qsql_last_insert_rowid`，SQL 裡是 `changes()`、`last_insert_rowid()`，handle 開啟以來的總數是 `qsql_total_changes`。

**handle 就是 session，交易屬於 handle。** `qsql_begin`（或 SQL 的 `BEGIN`）開的交易屬於那個 handle，不屬於執行緒：任何執行緒都可以透過同一個 handle 繼續、提交或取消它。別的 handle 的寫入會等它結束（最多 `busy_timeout` 秒，逾時是 `QSQL_BUSY`），別的 handle 的查詢不必等，讀到已提交的資料。執行緒結束不會結束它開的交易；`qsql_close` 會取消 handle 還開著的交易。

**執行緒。** 一個 handle 可以同時給多個執行緒用。會寫入的呼叫（`qsql_exec`、交易函式、會寫入的敘述的第一次 `qsql_step`）在同一個 handle 上一次一個；查詢可以同時進行。一個敘述同一時間只能給一個執行緒用，但可以換執行緒（例如在主執行緒綁定、在執行緒池執行）。錯誤訊息是每個執行緒各自一份：多個執行緒共用 handle 時，各自讀到的是自己那次失敗的訊息。

**每個 handle 自己的設定。** `PRAGMA foreign_keys`、`recursive_triggers`、`defer_foreign_keys`、`query_only` 只影響下指令的那個 handle。**`foreign_keys` 在 handle 開啟時就是開的**（SQLite 預設是關的）。`PRAGMA user_version` 這類數字存在檔案裡，每個 handle 看到的都一樣。

**停止。** `qsql_interrupt(db)` 可以從任何執行緒呼叫：這個 handle 正在執行的敘述回傳 `QSQL_INTERRUPT`，它寫到一半的內容取消（開著的交易保留，裡面之前做的事還在）。之後的呼叫照常執行。目前引擎在產生列的地方檢查（資料表的掃描、`generate_series`、遞迴的 `WITH`），兩張表之間的 join 迴圈裡還不會檢查。

**同一個檔案。** 一個檔案同時只能被一個行程開啟。同一個行程裡再 `qsql_open` 同一個檔案，得到連到同一個資料庫的另一個 handle（另一個 session）；最後一個 handle 關閉時檔案才關閉。路徑寫 `":memory:"` 得到一個只在記憶體裡、只屬於這個 handle 的資料庫，關閉就消失。

```c
#include <stdio.h>
#include "qsql.h"

static long long count(qsql *db) {
    qsql_stmt *st;
    long long n = -1;
    qsql_prepare(db, "SELECT count(*) FROM t", -1, &st);
    if (qsql_step(st) == QSQL_ROW)
        n = qsql_column_int64(st, 0);
    qsql_finalize(st);
    return n;
}

int main(void) {
    qsql_options o;
    qsql_options_init(&o);
    o.busy_timeout = 0.1;
    qsql *a, *b;
    qsql_open("tx.qsql", &o, &a, NULL);
    qsql_open("tx.qsql", NULL, &b, NULL);   /* 同一個資料庫的另一個 session */
    qsql_exec(a, "CREATE TABLE t (x INTEGER)");

    qsql_begin(a);
    qsql_exec(a, "INSERT INTO t VALUES (1)");
    printf("a 看到 %lld 列，b 看到 %lld 列\n", count(a), count(b));
    int rc = qsql_exec(b, "INSERT INTO t VALUES (2)");
    printf("b 寫入：%s\n", qsql_errname(rc));
    qsql_commit(a);
    rc = qsql_exec(b, "INSERT INTO t VALUES (2)");
    printf("a 提交之後 b 寫入：%s，共 %lld 列\n", qsql_errname(rc), count(a));

    /* 敘述可以比 handle 活得久：已經算好的列還能讀，要再執行就是 QSQL_MISUSE */
    qsql_stmt *st;
    qsql_prepare(b, "SELECT x FROM t ORDER BY x", -1, &st);
    qsql_step(st);
    qsql_close(b);
    printf("關閉之後：第一列 %lld，", (long long)qsql_column_int64(st, 0));
    printf("下一列 %s，", qsql_errname(qsql_step(st)));
    qsql_reset(st);
    rc = qsql_step(st);
    printf("重新執行 %s（%s）\n", qsql_errname(rc), qsql_stmt_errmsg(st));
    qsql_finalize(st);

    qsql_close(a);
    return 0;
}
```

```output
a 看到 1 列，b 看到 0 列
b 寫入：QSQL_BUSY
a 提交之後 b 寫入：QSQL_OK，共 2 列
關閉之後：第一列 1，下一列 QSQL_ROW，重新執行 QSQL_MISUSE（the database handle is closed）
```

## 參數名稱、row id、自訂函式

`qsql_create_function` 讓 SQL 呼叫 C 函式：函式用 `qsql_value_*` 讀參數，用 `qsql_result_*` 設定結果，用 `qsql_result_error` 回報錯誤。函式屬於開啟的資料庫（連到它的每個 handle 都能呼叫），在執行敘述的那個執行緒上被呼叫，所以必須能從任何執行緒呼叫；`destroy` 在函式被取代、收回、資料庫關閉時被呼叫一次。函式裡不能用執行這個敘述的 handle（`QSQL_MISUSE`）。

```c
#include <stdio.h>
#include <string.h>
#include "qsql.h"

/* 含稅價：整數四捨五入；不是數字就是錯誤 */
static void with_tax(qsql_context *ctx, int argc, qsql_value **argv) {
    (void)argc;
    int type = qsql_value_type(argv[0]);
    if (type != QSQL_INTEGER && type != QSQL_REAL) {
        qsql_result_error(ctx, "with_tax() 需要一個數字", -1);
        return;
    }
    double rate = *(const double *)qsql_user_data(ctx);
    qsql_result_int64(ctx, (int64_t)(qsql_value_double(argv[0]) * rate + 0.5));
}

int main(void) {
    qsql *db;
    if (qsql_open(":memory:", NULL, &db, NULL) != QSQL_OK)
        return 1;
    qsql_exec(db, "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price REAL)");

    qsql_stmt *ins;
    qsql_prepare(db, "INSERT INTO items (name, price) VALUES (:name, :price)", -1, &ins);
    const char *names[] = {"筆", "紙", "尺"};
    double prices[] = {20, 5.5, 12};
    for (int i = 0; i < 3; i++) {
        qsql_bind_text(ins, qsql_bind_parameter_index(ins, "name"), names[i], -1);
        qsql_bind_double(ins, qsql_bind_parameter_index(ins, ":price"), prices[i]);
        int rc = qsql_step(ins);
        printf("%s：%s，row id %lld\n", names[i], qsql_errname(rc), (long long)qsql_stmt_last_insert_rowid(ins));
        qsql_reset(ins);
    }
    qsql_finalize(ins);

    static double rate = 1.05;
    qsql_create_function(db, "with_tax", 1, with_tax, &rate, NULL);
    qsql_stmt *q;
    qsql_prepare(db, "SELECT name, with_tax(price) FROM items WHERE price > ? ORDER BY id", -1, &q);
    qsql_bind_double(q, 1, 10);
    while (qsql_step(q) == QSQL_ROW)
        printf("%s 含稅 %lld 元\n", qsql_column_text(q, 0, NULL), (long long)qsql_column_int64(q, 1));
    qsql_finalize(q);

    int rc = qsql_exec(db, "SELECT with_tax(name) FROM items");
    printf("%s: %s\n", qsql_errname(rc), qsql_errmsg(db));
    rc = qsql_exec(db, "INSERT INTO items VALUES (1, '筆', 20)");
    printf("%s / %s: %s\n", qsql_errname(rc), qsql_errname(qsql_extended_errcode(db)), qsql_errmsg(db));
    rc = qsql_exec(db, "INSERT INTO items (name, price) VALUES (NULL, 1)");
    printf("%s: %s\n", qsql_errname(qsql_extended_errcode(db)), qsql_errmsg(db));

    qsql_close(db);
    return 0;
}
```

```output
筆：QSQL_DONE，row id 1
紙：QSQL_DONE，row id 2
尺：QSQL_DONE，row id 3
筆 含稅 21 元
尺 含稅 13 元
QSQL_ERROR: invalid input: sql: with_tax(): with_tax() 需要一個數字
QSQL_CONSTRAINT / QSQL_CONSTRAINT_UNIQUE: UNIQUE constraint failed: items.id
QSQL_CONSTRAINT_NOTNULL: NOT NULL constraint failed: items.name
```

## 彙總函式與排序規則

`qsql_create_aggregate` 給 SQL 一個彙總函式：每一列呼叫 `step`，一組結束時呼叫 `final` 設定結果（沒有任何列的組也會呼叫）。每一組自己的資料放在 `qsql_aggregate_context(ctx, 大小)` 給的記憶體裡：第一次要時配置並清成 0，之後每次都是同一塊，`final` 回傳之後釋放；在 `final` 裡用大小 `0` 取得，拿到 `NULL` 表示這一組沒有任何列。同時給 `value`（到目前為止的結果）與 `inverse`（拿回框架離開的列），它也能當視窗函式（`OVER (...)`）。執行緒、錯誤、`user_data` 與 `destroy` 都和 `qsql_create_function` 一樣；敘述失敗時，已經開始的組照樣會呼叫 `final`，讓它釋放組裡的東西（結果不會用到）。

`qsql_create_collation` 給 SQL 一個排序規則：`... COLLATE 名稱` 用比較函式排文字，負數、`0`、正數表示前、相等、後。它只用在查詢裡：欄位與索引只能宣告成 `BINARY` 或 `NOCASE`（檔案只記得這兩種），索引也不會用在這樣的比較與排序上。

```c
#include <stdio.h>
#include <string.h>
#include "qsql.h"

/* 平均：加總與筆數放在這一組自己的記憶體裡 */
typedef struct { double sum; int64_t n; } mean_t;

static void mean_step(qsql_context *ctx, int argc, qsql_value **argv) {
    (void)argc;
    mean_t *m = qsql_aggregate_context(ctx, sizeof(mean_t));
    m->sum += qsql_value_double(argv[0]);
    m->n++;
}

static void mean_inverse(qsql_context *ctx, int argc, qsql_value **argv) {
    (void)argc;
    mean_t *m = qsql_aggregate_context(ctx, sizeof(mean_t));
    m->sum -= qsql_value_double(argv[0]);
    m->n--;
}

static void mean_result(qsql_context *ctx) {
    mean_t *m = qsql_aggregate_context(ctx, 0);
    if (m == NULL || m->n == 0)
        qsql_result_null(ctx);
    else
        qsql_result_double(ctx, m->sum / (double)m->n);
}

/* 只比長度：一樣長就相等 */
static int by_length(void *data, const char *a, size_t na, const char *b, size_t nb) {
    (void)data, (void)a, (void)b;
    return na < nb ? -1 : na > nb;
}

int main(void) {
    qsql *db;
    if (qsql_open(":memory:", NULL, &db, NULL) != QSQL_OK)
        return 1;
    qsql_exec(db, "CREATE TABLE sales (shop TEXT, day INTEGER, amount REAL); "
                  "INSERT INTO sales VALUES ('台北', 1, 100), ('台北', 2, 300), ('台北', 3, 200), ('新竹', 1, 50), ('新竹', 2, 70)");
    qsql_create_aggregate(db, "mean", 1, mean_step, mean_result, mean_result, mean_inverse, NULL, NULL);

    qsql_stmt *q;
    qsql_prepare(db, "SELECT shop, mean(amount) FROM sales GROUP BY shop ORDER BY shop", -1, &q);
    while (qsql_step(q) == QSQL_ROW)
        printf("%s 平均 %.1f\n", qsql_column_text(q, 0, NULL), qsql_column_double(q, 1));
    qsql_finalize(q);
    qsql_prepare(db, "SELECT day, mean(amount) OVER (ORDER BY day ROWS 1 PRECEDING) FROM sales WHERE shop = '台北' ORDER BY day", -1, &q);
    while (qsql_step(q) == QSQL_ROW)
        printf("第 %lld 天，近兩天平均 %.1f\n", (long long)qsql_column_int64(q, 0), qsql_column_double(q, 1));
    qsql_finalize(q);

    qsql_create_collation(db, "by_length", by_length, NULL, NULL);
    qsql_exec(db, "CREATE TABLE tags (name TEXT); INSERT INTO tags VALUES ('python'), ('go'), ('rust'), ('c'), ('java')");
    qsql_prepare(db, "SELECT group_concat(name, ' ' ORDER BY name COLLATE by_length, name), count(DISTINCT name COLLATE by_length) FROM tags", -1, &q);
    if (qsql_step(q) == QSQL_ROW)
        printf("%s（%lld 種長度）\n", qsql_column_text(q, 0, NULL), (long long)qsql_column_int64(q, 1));
    qsql_finalize(q);
    int rc = qsql_exec(db, "CREATE TABLE named (name TEXT COLLATE by_length)");
    printf("%s: %s\n", qsql_errname(rc), qsql_errmsg(db));

    qsql_close(db);
    return 0;
}
```

```output
台北 平均 200.0
新竹 平均 60.0
第 1 天，近兩天平均 100.0
第 2 天，近兩天平均 200.0
第 3 天，近兩天平均 250.0
c go java rust python（4 種長度）
QSQL_ERROR: invalid input: sql: a column can be declared COLLATE BINARY or NOCASE only: COLLATE by_length would need another file format; a query compares by it without one (name COLLATE by_length)
```

## 給其他語言的綁定

寫綁定時用得到的幾點：

- **一個語言層的連線物件對應一個 handle。** 每個 handle 是自己的 session，交易跟著它走，不管語言執行環境把工作排到哪個執行緒（執行緒池、Go 的 goroutine 會換 OS 執行緒，都沒有關係）。
- **非同步執行。** 在主執行緒綁定參數，在背景執行緒呼叫第一次 `qsql_step`（重的工作都在這裡），回到主執行緒再讀列。在背景執行緒讀結果時用 `qsql_stmt_errmsg`、`qsql_stmt_changes`、`qsql_stmt_last_insert_rowid`：它們屬於敘述，不會被同一個 handle 上其他執行緒的呼叫蓋掉，也不必碰可能已經被關閉的 handle。
- **垃圾回收。** 物件被回收時呼叫 `qsql_finalize`／`qsql_close` 就好。敘述可以在 handle 關閉之後才釋放，順序不拘。
- **`qsql_commit_or_rollback`** 適合實作 `transaction(fn)`：提交失敗（例如同步的 embedding 模型連不上）時把交易取消，訊息會說明，不會留下呼叫端無法結束的交易。
- **結構的大小。** `qsql_options`、`qsql_http_options` 的第一個欄位是結構的大小，用 `qsql_options_init`／`qsql_http_options_init` 填好再改；之後的版本加欄位時，舊程式不必重新編譯。
- `qsql_stmt_info(stmt)` 以 JSON 說明上一次 `retrieve()` 是怎麼回答的（方法、合格段落數、預估召回、`fallback`）。
- **自訂函式與執行緒。** `qsql_create_function`、`qsql_create_aggregate`、`qsql_create_collation` 的函式在執行敘述的執行緒上被呼叫。語言的函式只能在自己的執行緒上執行時（JavaScript、有 GIL 的直譯器），在函式裡比對執行緒，不對就用 `qsql_result_error` 說明，不要等：[Node.js 套件](node.md)就是這樣拒絕非同步執行裡的呼叫。函式丟出的例外可以先存起來，等執行敘述的呼叫回傳錯誤時再丟出。
- **`qsql_interrupt`** 可以從任何執行緒呼叫，適合實作語言層的取消（例如 promise 的取消、逾時）。
- `qsql_register_http_embedder` 註冊 OpenAI 相容的 embeddings 端點（見 [embedding 模型](embedding.md)）。C 介面沒有「用呼叫端的函式當模型」：模型由引擎在自己的執行緒上呼叫，請用 HTTP 端點。

其餘的操作都是 SQL：`SELECT status()`、`SELECT embed_pending()`、`SELECT retrieval_indexes()`、`CHECKPOINT`、`VACUUM`（見 [SQL 語法參考](sql.md)）。
