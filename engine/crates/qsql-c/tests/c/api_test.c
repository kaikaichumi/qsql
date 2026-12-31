/*
 * The C interface as a C program uses it: every type in and out, the error paths, who owns
 * which memory, handles and statements across threads.
 *
 *     api_test DIR [EMBEDDINGS_URL]     run the tests in the empty directory DIR
 *     api_test open FILE                open FILE, which another process holds: prints the code
 *
 * Run by tests/c_programs.rs, which compiles it against include/qsql.h and the library.
 */
#ifndef _WIN32
/* (nanosleep and the threads are POSIX's, which a compiler told -std=c11 hides until asked) */
#define _POSIX_C_SOURCE 200809L
#endif
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "qsql.h"

#ifdef _WIN32
#include <windows.h>
typedef HANDLE thread_t;
typedef struct { void (*fn)(void *); void *arg; } job_t;
static DWORD WINAPI thread_main(LPVOID p) { job_t *j = (job_t *)p; j->fn(j->arg); return 0; }
static void start_thread(thread_t *t, job_t *j) { *t = CreateThread(NULL, 0, thread_main, j, 0, NULL); }
static void join_thread(thread_t t) { WaitForSingleObject(t, INFINITE); CloseHandle(t); }
static void sleep_ms(int ms) { Sleep(ms); }
#else
#include <pthread.h>
typedef pthread_t thread_t;
typedef struct { void (*fn)(void *); void *arg; } job_t;
static void *thread_main(void *p) { job_t *j = (job_t *)p; j->fn(j->arg); return NULL; }
static void start_thread(thread_t *t, job_t *j) { pthread_create(t, NULL, thread_main, j); }
static void join_thread(thread_t t) { pthread_join(t, NULL); }
#include <time.h>
static void sleep_ms(int ms) { struct timespec ts = {ms / 1000, (ms % 1000) * 1000000L}; nanosleep(&ts, NULL); }
#endif

static int failures = 0;
static int checks = 0;

#define CHECK(cond, ...)                                                    \
    do {                                                                    \
        checks++;                                                           \
        if (!(cond)) {                                                      \
            failures++;                                                     \
            printf("FAILED %s:%d: %s: ", __FILE__, __LINE__, #cond);        \
            printf(__VA_ARGS__);                                            \
            printf("\n");                                                   \
        }                                                                   \
    } while (0)

#define EXPECT(db, call, want)                                                                 \
    do {                                                                                       \
        int rc_ = (call);                                                                      \
        CHECK(rc_ == (want), "%s gave %s, wanted %s: %s", #call, qsql_errname(rc_),            \
              qsql_errname(want), qsql_errmsg(db));                                            \
    } while (0)

static char dir[1024];

static const char *in_dir(const char *name) {
    static char buf[1200];
    snprintf(buf, sizeof buf, "%s/%s", dir, name);
    return buf;
}

static qsql *open_db(const char *name, double busy_timeout) {
    qsql_options o;
    qsql_options_init(&o);
    o.busy_timeout = busy_timeout;
    o.memory_budget = "64M";
    qsql *db = NULL;
    char *err = NULL;
    int rc = qsql_open(in_dir(name), &o, &db, &err);
    CHECK(rc == QSQL_OK && db != NULL && err == NULL, "open %s: %s", name, err ? err : "");
    qsql_free(err);
    return db;
}

/* the number of rows of `sql`, through a statement of its own */
static int64_t count(qsql *db, const char *sql) {
    qsql_stmt *st = NULL;
    int64_t n = -1;
    if (qsql_prepare(db, sql, -1, &st) == QSQL_OK && qsql_step(st) == QSQL_ROW)
        n = qsql_column_int64(st, 0);
    qsql_finalize(st);
    return n;
}

static void version(void) {
    CHECK(strcmp(qsql_version(), QSQL_VERSION) == 0, "library %s, header %s", qsql_version(), QSQL_VERSION);
    CHECK(qsql_version_number() == QSQL_VERSION_NUMBER, "%d", qsql_version_number());
    CHECK(strcmp(qsql_errname(QSQL_BUSY), "QSQL_BUSY") == 0, "%s", qsql_errname(QSQL_BUSY));
    CHECK(strcmp(qsql_errname(12345), "QSQL_UNKNOWN") == 0, "%s", qsql_errname(12345));
}

static void opening(void) {
    qsql_options o;
    qsql *db = (qsql *)1;
    char *err = NULL;

    /* a file that is not there, with create = 0: no handle, a message to free */
    qsql_options_init(&o);
    o.create = 0;
    CHECK(qsql_open(in_dir("missing.qsql"), &o, &db, &err) == QSQL_ERROR, "create = 0");
    CHECK(db == NULL, "no handle on failure");
    CHECK(err != NULL && strstr(err, "does not exist") != NULL, "%s", err ? err : "(none)");
    qsql_free(err);

    /* a budget that is no size */
    qsql_options_init(&o);
    o.memory_budget = "lots";
    err = NULL;
    CHECK(qsql_open(in_dir("budget.qsql"), &o, &db, &err) == QSQL_ERROR && err && strstr(err, "512M"), "%s", err ? err : "");
    qsql_free(err);

    /* options whose size was never set */
    memset(&o, 0, sizeof o);
    err = NULL;
    CHECK(qsql_open(in_dir("size.qsql"), &o, &db, &err) == QSQL_MISUSE && err && strstr(err, "qsql_options_init"), "%s", err ? err : "");
    qsql_free(err);

    /* no message asked for */
    o.size = 0;
    CHECK(qsql_open(in_dir("size.qsql"), &o, &db, NULL) == QSQL_MISUSE, "without errmsg");
    qsql_free(NULL);

    /* NULL handles */
    CHECK(qsql_close(NULL) == QSQL_OK, "close NULL");
    CHECK(qsql_finalize(NULL) == QSQL_OK, "finalize NULL");
    CHECK(qsql_exec(NULL, "SELECT 1") == QSQL_MISUSE, "exec NULL");
    CHECK(qsql_step(NULL) == QSQL_MISUSE, "step NULL");
    CHECK(qsql_bind_int64(NULL, 1, 1) == QSQL_MISUSE, "bind NULL");
    CHECK(qsql_errmsg(NULL) != NULL, "errmsg NULL");
    CHECK(qsql_column_text(NULL, 0, NULL) == NULL, "column NULL");
}

static void values(qsql *db) {
    EXPECT(db, qsql_exec(db, "CREATE TABLE t (id INTEGER PRIMARY KEY, i INTEGER, r REAL, s TEXT, b BLOB, v VECTOR(3), j JSON, f BOOLEAN, n TEXT)"), QSQL_OK);

    qsql_stmt *ins = NULL;
    EXPECT(db, qsql_prepare(db, "INSERT INTO t VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)", -1, &ins), QSQL_OK);
    CHECK(qsql_bind_parameter_count(ins) == 9, "%d", qsql_bind_parameter_count(ins));
    CHECK(qsql_stmt_readonly(ins) == 0, "an INSERT writes");
    CHECK(strcmp(qsql_sql(ins), "INSERT INTO t VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)") == 0, "%s", qsql_sql(ins));

    /* every value is copied: the buffers are overwritten right after binding */
    char text[16] = "a\0b \xe5\x8f\xb0";
    unsigned char blob[4] = {0, 255, 7, 0};
    float vec[3] = {0.5f, -1.0f, 2.25f};
    char json[64] = "{\"tags\": [\"x\", 1], \"ok\": true}";
    EXPECT(db, qsql_bind_int64(ins, 1, 1), QSQL_OK);
    EXPECT(db, qsql_bind_int64(ins, 2, INT64_MIN), QSQL_OK);
    EXPECT(db, qsql_bind_double(ins, 3, -2.5), QSQL_OK);
    EXPECT(db, qsql_bind_text(ins, 4, text, 7), QSQL_OK);
    EXPECT(db, qsql_bind_blob(ins, 5, blob, sizeof blob), QSQL_OK);
    EXPECT(db, qsql_bind_vector(ins, 6, vec, 3), QSQL_OK);
    EXPECT(db, qsql_bind_json(ins, 7, json, -1), QSQL_OK);
    EXPECT(db, qsql_bind_bool(ins, 8, 1), QSQL_OK);
    EXPECT(db, qsql_bind_null(ins, 9), QSQL_OK);
    memset(text, 'z', sizeof text);
    memset(blob, 9, sizeof blob);
    vec[0] = 99.0f;
    memset(json, ' ', sizeof json - 1);

    int rc;
    while ((rc = qsql_step(ins)) == QSQL_ROW) {}
    CHECK(rc == QSQL_DONE, "insert: %s %s", qsql_errname(rc), qsql_errmsg(db));
    CHECK(qsql_changes(db) == 1, "changes %lld", (long long)qsql_changes(db));
    CHECK(qsql_stmt_changes(ins) == 1, "statement changes %lld", (long long)qsql_stmt_changes(ins));

    /* again with the next id, an empty blob and an empty vector refused by VECTOR(3) */
    EXPECT(db, qsql_step(ins), QSQL_MISUSE);
    EXPECT(db, qsql_bind_int64(ins, 1, 2), QSQL_MISUSE);
    EXPECT(db, qsql_reset(ins), QSQL_OK);
    EXPECT(db, qsql_bind_int64(ins, 1, 2), QSQL_OK);
    EXPECT(db, qsql_bind_blob(ins, 5, NULL, 0), QSQL_OK);
    EXPECT(db, qsql_bind_vector(ins, 6, NULL, 0), QSQL_OK);
    EXPECT(db, qsql_step(ins), QSQL_CONSTRAINT);
    CHECK(strcmp(qsql_stmt_errmsg(ins), "t.v: a vector of 0 dimensions for VECTOR(3)") == 0, "%s", qsql_stmt_errmsg(ins));
    CHECK(qsql_stmt_errcode(ins) == QSQL_CONSTRAINT, "%d", qsql_stmt_errcode(ins));
    CHECK(qsql_stmt_extended_errcode(ins) == QSQL_CONSTRAINT_DATATYPE, "%d", qsql_stmt_extended_errcode(ins));
    CHECK(strcmp(qsql_errmsg(db), qsql_stmt_errmsg(ins)) == 0, "the same message on the handle");
    EXPECT(db, qsql_reset(ins), QSQL_OK);
    CHECK(qsql_stmt_errcode(ins) == QSQL_OK && strcmp(qsql_stmt_errmsg(ins), "not an error") == 0, "%s", qsql_stmt_errmsg(ins));
    EXPECT(db, qsql_bind_null(ins, 6), QSQL_OK);
    while ((rc = qsql_step(ins)) == QSQL_ROW) {}
    CHECK(rc == QSQL_DONE, "second insert: %s", qsql_errmsg(db));
    qsql_finalize(ins);

    qsql_stmt *st = NULL;
    EXPECT(db, qsql_prepare(db, "SELECT i, r, s, b, v, j, f, n, id FROM t ORDER BY id", -1, &st), QSQL_OK);
    CHECK(qsql_stmt_readonly(st) == 1, "a SELECT reads");
    CHECK(qsql_column_count(st) == 0, "no columns before the first step");
    EXPECT(db, qsql_step(st), QSQL_ROW);
    CHECK(qsql_column_count(st) == 9, "%d", qsql_column_count(st));
    CHECK(strcmp(qsql_column_name(st, 2), "s") == 0, "%s", qsql_column_name(st, 2));
    CHECK(qsql_column_name(st, 9) == NULL, "name out of range");

    CHECK(qsql_column_type(st, 0) == QSQL_INTEGER && qsql_column_int64(st, 0) == INT64_MIN, "int");
    CHECK(qsql_column_type(st, 1) == QSQL_REAL && qsql_column_double(st, 1) == -2.5, "real");
    CHECK(qsql_column_int64(st, 1) == -2, "a real cut toward zero: %lld", (long long)qsql_column_int64(st, 1));

    size_t n = 0;
    const char *s = qsql_column_text(st, 2, &n);
    CHECK(qsql_column_type(st, 2) == QSQL_TEXT && n == 7 && memcmp(s, "a\0b \xe5\x8f\xb0", 7) == 0 && s[7] == '\0', "text of %zu bytes", n);
    const unsigned char *b = (const unsigned char *)qsql_column_blob(st, 3, &n);
    CHECK(qsql_column_type(st, 3) == QSQL_BLOB && n == 4 && b[0] == 0 && b[1] == 255 && b[2] == 7 && b[3] == 0, "blob of %zu", n);
    const float *v = qsql_column_vector(st, 4, &n);
    CHECK(qsql_column_type(st, 4) == QSQL_VECTOR && n == 3 && v[0] == 0.5f && v[1] == -1.0f && v[2] == 2.25f, "vector of %zu", n);
    CHECK(qsql_column_type(st, 5) == QSQL_JSON, "json type %d", qsql_column_type(st, 5));
    const char *j = qsql_column_json(st, 5, &n);
    CHECK(j && strstr(j, "\"tags\":[\"x\",1]") && strlen(j) == n, "json %s", j ? j : "(null)");
    CHECK(qsql_column_text(st, 5, NULL) == j, "the text of a JSON value is its JSON");
    CHECK(qsql_column_type(st, 6) == QSQL_BOOLEAN && qsql_column_bool(st, 6) == 1 && qsql_column_int64(st, 6) == 1, "bool");
    CHECK(qsql_column_type(st, 7) == QSQL_NULL && qsql_column_text(st, 7, &n) == NULL && n == 0, "null");

    /* every value as JSON */
    CHECK(strcmp(qsql_column_json(st, 0, NULL), "-9223372036854775808") == 0, "%s", qsql_column_json(st, 0, NULL));
    CHECK(strcmp(qsql_column_json(st, 2, NULL), "\"a\\u0000b \xe5\x8f\xb0\"") == 0, "%s", qsql_column_json(st, 2, NULL));
    CHECK(strcmp(qsql_column_json(st, 3, NULL), "{\"$blob\":\"AP8HAA==\"}") == 0, "%s", qsql_column_json(st, 3, NULL));
    CHECK(strcmp(qsql_column_json(st, 4, NULL), "[0.5,-1.0,2.25]") == 0, "%s", qsql_column_json(st, 4, NULL));
    CHECK(strcmp(qsql_column_json(st, 6, NULL), "true") == 0, "%s", qsql_column_json(st, 6, NULL));
    CHECK(strcmp(qsql_column_json(st, 7, NULL), "null") == 0, "%s", qsql_column_json(st, 7, NULL));

    /* the wrong getter reads NULL; a column out of range too */
    CHECK(qsql_column_vector(st, 2, &n) == NULL && n == 0, "vector of a text");
    CHECK(qsql_column_text(st, 0, NULL) == NULL, "text of an integer");
    CHECK(qsql_column_type(st, 42) == QSQL_NULL && qsql_column_int64(st, -1) == 0, "out of range");

    EXPECT(db, qsql_step(st), QSQL_ROW);
    CHECK(qsql_column_int64(st, 8) == 2, "second row");
    CHECK(qsql_column_blob(st, 3, &n) != NULL || n == 0, "empty blob");
    CHECK(qsql_column_type(st, 3) == QSQL_BLOB && n == 0, "empty blob: type %d, %zu bytes", qsql_column_type(st, 3), n);
    CHECK(qsql_column_type(st, 4) == QSQL_NULL, "vector NULL");
    EXPECT(db, qsql_step(st), QSQL_DONE);
    CHECK(qsql_column_type(st, 0) == QSQL_NULL, "no row after DONE");
    qsql_finalize(st);

    /* several statements in one text: the rows of the last */
    EXPECT(db, qsql_prepare(db, "SELECT 1; SELECT 2 AS two, 'x' AS ex", -1, &st), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ROW);
    CHECK(qsql_column_count(st) == 2 && qsql_column_int64(st, 0) == 2 && strcmp(qsql_column_name(st, 1), "ex") == 0, "last statement");
    qsql_finalize(st);

    /* a text given with its length, not ending in NUL */
    const char *sql = "SELECT 7 AS seven; and nothing after";
    EXPECT(db, qsql_prepare(db, sql, 17, &st), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ROW);
    CHECK(qsql_column_int64(st, 0) == 7 && strcmp(qsql_sql(st), "SELECT 7 AS seven") == 0, "%s", qsql_sql(st));
    qsql_finalize(st);
}

static void errors(qsql *db) {
    qsql_stmt *st = (qsql_stmt *)1;
    /* a syntax error is reported by prepare, and no statement is made */
    EXPECT(db, qsql_prepare(db, "SELEC 1", -1, &st), QSQL_ERROR);
    CHECK(st == NULL, "no statement on failure");
    CHECK(qsql_errcode(db) == QSQL_ERROR && strstr(qsql_errmsg(db), "sql:") != NULL, "%s", qsql_errmsg(db));

    /* the message stays while other handles are used, and goes with this thread's next call */
    const char *msg = qsql_errmsg(db);
    EXPECT(db, qsql_exec(db, "SELECT 1"), QSQL_OK);
    CHECK(qsql_errcode(db) == QSQL_OK && strcmp(qsql_errmsg(db), "not an error") == 0, "%s", qsql_errmsg(db));
    (void)msg;

    /* an unknown table is found when the statement runs */
    EXPECT(db, qsql_prepare(db, "SELECT * FROM nowhere", -1, &st), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ERROR);
    CHECK(strstr(qsql_errmsg(db), "nowhere") != NULL, "%s", qsql_errmsg(db));
    EXPECT(db, qsql_step(st), QSQL_MISUSE);
    EXPECT(db, qsql_reset(st), QSQL_OK);
    qsql_finalize(st);

    /* parameters: out of range, not bound, not UTF-8, not JSON, the wrong type */
    EXPECT(db, qsql_prepare(db, "SELECT $1 + $2", -1, &st), QSQL_OK);
    CHECK(qsql_bind_parameter_count(st) == 2, "%d", qsql_bind_parameter_count(st));
    CHECK(qsql_bind_parameter_name(st, 1) == NULL, "a numbered parameter has no name");
    CHECK(qsql_bind_parameter_index(st, ":x") == 0, "no named parameter");
    EXPECT(db, qsql_bind_int64(st, 0, 1), QSQL_RANGE);
    EXPECT(db, qsql_bind_int64(st, 3, 1), QSQL_RANGE);
    CHECK(strstr(qsql_errmsg(db), "2 parameters") != NULL, "%s", qsql_errmsg(db));
    EXPECT(db, qsql_bind_int64(st, 1, 40), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ERROR);
    CHECK(strstr(qsql_errmsg(db), "parameter 2 is not bound") != NULL, "%s", qsql_errmsg(db));
    EXPECT(db, qsql_bind_int64(st, 2, 2), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ROW);
    CHECK(qsql_column_int64(st, 0) == 42, "%lld", (long long)qsql_column_int64(st, 0));
    EXPECT(db, qsql_reset(st), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ROW);
    CHECK(qsql_column_int64(st, 0) == 42, "bindings stay across a reset");
    EXPECT(db, qsql_reset(st), QSQL_OK);
    EXPECT(db, qsql_clear_bindings(st), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ERROR);
    EXPECT(db, qsql_bind_text(st, 1, "\xff\xfe", -1), QSQL_ERROR);
    CHECK(strstr(qsql_errmsg(db), "UTF-8") != NULL, "%s", qsql_errmsg(db));
    EXPECT(db, qsql_bind_json(st, 1, "{not json", -1), QSQL_ERROR);
    EXPECT(db, qsql_bind_text(st, 1, NULL, 3), QSQL_MISUSE);
    EXPECT(db, qsql_bind_blob(st, 1, NULL, 3), QSQL_MISUSE);
    qsql_finalize(st);

    EXPECT(db, qsql_prepare(db, "INSERT INTO t (id, i) VALUES (?, ?)", -1, &st), QSQL_OK);
    qsql_bind_int64(st, 1, 10);
    qsql_bind_text(st, 2, "not a number", -1);
    EXPECT(db, qsql_step(st), QSQL_CONSTRAINT);
    CHECK(strcmp(qsql_errmsg(db), "cannot store TEXT value in INTEGER column t.i") == 0, "%s", qsql_errmsg(db));
    CHECK(qsql_extended_errcode(db) == QSQL_CONSTRAINT_DATATYPE, "%s", qsql_errname(qsql_extended_errcode(db)));
    qsql_finalize(st);

    /* a primary key that is there already: SQLite's code and words */
    EXPECT(db, qsql_exec(db, "INSERT INTO t (id) VALUES (1)"), QSQL_CONSTRAINT);
    CHECK(qsql_extended_errcode(db) == QSQL_CONSTRAINT_UNIQUE && strcmp(qsql_errname(qsql_extended_errcode(db)), "QSQL_CONSTRAINT_UNIQUE") == 0, "%d", qsql_extended_errcode(db));
    CHECK(strcmp(qsql_errmsg(db), "UNIQUE constraint failed: t.id") == 0, "%s", qsql_errmsg(db));
    CHECK(qsql_errcode(db) == QSQL_CONSTRAINT, "the code alone: %d", qsql_errcode(db));
    EXPECT(db, qsql_exec(db, "CREATE TABLE nn (a TEXT NOT NULL, b INTEGER CHECK (b > 0))"), QSQL_OK);
    EXPECT(db, qsql_exec(db, "INSERT INTO nn VALUES (NULL, 1)"), QSQL_CONSTRAINT);
    CHECK(qsql_extended_errcode(db) == QSQL_CONSTRAINT_NOTNULL && strcmp(qsql_errmsg(db), "NOT NULL constraint failed: nn.a") == 0, "%s", qsql_errmsg(db));
    EXPECT(db, qsql_exec(db, "INSERT INTO nn VALUES ('x', 0)"), QSQL_CONSTRAINT);
    CHECK(qsql_extended_errcode(db) == QSQL_CONSTRAINT_CHECK && strstr(qsql_errmsg(db), "CHECK constraint failed") == qsql_errmsg(db), "%s", qsql_errmsg(db));

    /* transactions that are not there, or are already */
    EXPECT(db, qsql_commit(db), QSQL_TRANSACTION);
    EXPECT(db, qsql_rollback(db), QSQL_TRANSACTION);
    EXPECT(db, qsql_begin(db), QSQL_OK);
    EXPECT(db, qsql_begin(db), QSQL_TRANSACTION);
    EXPECT(db, qsql_exec(db, "BEGIN"), QSQL_TRANSACTION);
    EXPECT(db, qsql_rollback(db), QSQL_OK);

    /* a second handle may not ask for another budget */
    qsql_options o;
    qsql_options_init(&o);
    o.memory_budget = "unlimited";
    qsql *other = NULL;
    char *err = NULL;
    CHECK(qsql_open(in_dir("c.qsql"), &o, &other, &err) == QSQL_ERROR && err && strstr(err, "already open in this process"), "%s", err ? err : "");
    qsql_free(err);
    /* one that names none takes the budget the database has */
    qsql_options_init(&o);
    CHECK(qsql_open(in_dir("c.qsql"), &o, &other, NULL) == QSQL_OK, "no budget named");
    qsql_close(other);
}

static void transactions(qsql *db) {
    qsql *db2 = open_db("c.qsql", 0.2);
    CHECK(db2 != NULL && db2 != db, "a second handle to the open file");

    int64_t before = count(db, "SELECT count(*) FROM t");
    EXPECT(db, qsql_begin(db), QSQL_OK);
    CHECK(qsql_in_transaction(db) == 1 && qsql_in_transaction(db2) == 0, "the transaction is the first handle's");
    EXPECT(db, qsql_exec(db, "INSERT INTO t (id, s) VALUES (100, 'in a transaction')"), QSQL_OK);
    CHECK(count(db, "SELECT count(*) FROM t") == before + 1, "the handle reads its own transaction");
    CHECK(count(db2, "SELECT count(*) FROM t") == before, "another handle reads what is committed");
    EXPECT(db2, qsql_exec(db2, "INSERT INTO t (id) VALUES (101)"), QSQL_BUSY);
    CHECK(strstr(qsql_errmsg(db2), "busy") != NULL, "%s", qsql_errmsg(db2));
    EXPECT(db, qsql_rollback(db), QSQL_OK);
    CHECK(count(db, "SELECT count(*) FROM t") == before, "rolled back");
    EXPECT(db2, qsql_exec(db2, "INSERT INTO t (id) VALUES (101)"), QSQL_OK);
    CHECK(count(db, "SELECT count(*) FROM t") == before + 1, "committed by itself");

    /* closing a handle takes its transaction back */
    EXPECT(db2, qsql_begin(db2), QSQL_OK);
    EXPECT(db2, qsql_exec(db2, "INSERT INTO t (id) VALUES (102)"), QSQL_OK);
    qsql_close(db2);
    CHECK(count(db, "SELECT count(*) FROM t WHERE id = 102") == 0, "rolled back at close");
    EXPECT(db, qsql_exec(db, "INSERT INTO t (id) VALUES (102)"), QSQL_OK);
    EXPECT(db, qsql_commit_or_rollback(db), QSQL_TRANSACTION);
}

/* ---- threads ---- */

struct shared_handle {
    qsql *db;
    int id;
    int ok;
};

static void insert_in_thread(void *p) {
    struct shared_handle *h = (struct shared_handle *)p;
    char sql[128];
    snprintf(sql, sizeof sql, "INSERT INTO t (id, s) VALUES (%d, 'from a thread')", h->id);
    h->ok = qsql_exec(h->db, sql) == QSQL_OK && qsql_in_transaction(h->db) == 1;
}

static void commit_in_thread(void *p) {
    struct shared_handle *h = (struct shared_handle *)p;
    h->ok = qsql_commit(h->db) == QSQL_OK;
}

static void own_error_in_thread(void *p) {
    struct shared_handle *h = (struct shared_handle *)p;
    char sql[64], want[32];
    snprintf(sql, sizeof sql, "SELECT * FROM missing_%d", h->id);
    snprintf(want, sizeof want, "missing_%d", h->id);
    h->ok = 1;
    for (int i = 0; i < 200; i++) {
        if (qsql_exec(h->db, sql) != QSQL_ERROR || strstr(qsql_errmsg(h->db), want) == NULL) {
            h->ok = 0;
            printf("thread %d read: %s\n", h->id, qsql_errmsg(h->db));
            return;
        }
    }
}

static void read_in_thread(void *p) {
    struct shared_handle *h = (struct shared_handle *)p;
    qsql_stmt *st = NULL;
    h->ok = qsql_prepare(h->db, "SELECT count(*) FROM t WHERE id >= ?", -1, &st) == QSQL_OK;
    for (int i = 0; i < 200 && h->ok; i++) {
        h->ok = qsql_bind_int64(st, 1, 0) == QSQL_OK && qsql_step(st) == QSQL_ROW && qsql_column_int64(st, 0) > 0 && qsql_reset(st) == QSQL_OK;
    }
    qsql_finalize(st);
}

/* a statement prepared on one thread and stepped on another */
static void step_in_thread(void *p) {
    qsql_stmt *st = (qsql_stmt *)p;
    int rc = qsql_step(st);
    if (rc != QSQL_ROW || qsql_column_int64(st, 0) != 5)
        printf("FAILED: step in another thread gave %s\n", qsql_errname(rc)), failures++;
}

static void threads(qsql *db) {
    /* a transaction belongs to the handle: begun here, written in one thread, committed in another */
    EXPECT(db, qsql_begin(db), QSQL_OK);
    struct shared_handle a = {db, 200, 0}, c = {db, 0, 0};
    job_t ja = {insert_in_thread, &a}, jc = {commit_in_thread, &c};
    thread_t t;
    start_thread(&t, &ja);
    join_thread(t);
    CHECK(a.ok, "the thread wrote inside the handle's transaction");
    CHECK(count(db, "SELECT count(*) FROM t WHERE id = 200") == 1, "seen by the handle");
    start_thread(&t, &jc);
    join_thread(t);
    CHECK(c.ok && qsql_in_transaction(db) == 0, "committed by a third thread");

    /* a thread that begins and ends leaves the transaction to the handle */
    EXPECT(db, qsql_begin(db), QSQL_OK);
    a.id = 201;
    start_thread(&t, &ja);
    join_thread(t);
    CHECK(qsql_in_transaction(db) == 1, "the thread ended, the transaction stays");
    EXPECT(db, qsql_rollback(db), QSQL_OK);
    CHECK(count(db, "SELECT count(*) FROM t WHERE id = 201") == 0, "rolled back from here");

    /* each thread reads the message of its own failure */
    struct shared_handle e[4];
    job_t je[4];
    thread_t te[4];
    for (int i = 0; i < 4; i++) {
        e[i].db = db, e[i].id = i, e[i].ok = 0;
        je[i].fn = own_error_in_thread, je[i].arg = &e[i];
        start_thread(&te[i], &je[i]);
    }
    for (int i = 0; i < 4; i++) {
        join_thread(te[i]);
        CHECK(e[i].ok, "thread %d read another thread's message", i);
    }

    /* reads side by side on one handle, while it writes */
    struct shared_handle r[4];
    job_t jr[4];
    thread_t tr[4];
    for (int i = 0; i < 4; i++) {
        r[i].db = db, r[i].id = i, r[i].ok = 0;
        jr[i].fn = read_in_thread, jr[i].arg = &r[i];
        start_thread(&tr[i], &jr[i]);
    }
    for (int i = 0; i < 20; i++) {
        char sql[96];
        snprintf(sql, sizeof sql, "INSERT INTO t (id) VALUES (%d)", 300 + i);
        EXPECT(db, qsql_exec(db, sql), QSQL_OK);
    }
    for (int i = 0; i < 4; i++) {
        join_thread(tr[i]);
        CHECK(r[i].ok, "reader %d", i);
    }

    qsql_stmt *st = NULL;
    EXPECT(db, qsql_prepare(db, "SELECT 5", -1, &st), QSQL_OK);
    job_t js = {step_in_thread, st};
    start_thread(&t, &js);
    join_thread(t);
    CHECK(qsql_column_int64(st, 0) == 5, "the row is read back here");
    qsql_finalize(st);
}

/* ---- parameters by name, row ids, interrupts, settings per handle, savepoints ---- */

static void named_parameters(qsql *db) {
    qsql_stmt *st = NULL;
    EXPECT(db, qsql_prepare(db, "SELECT :a + @b AS s, $c AS c, :a AS again, @a AS same", -1, &st), QSQL_OK);
    CHECK(qsql_bind_parameter_count(st) == 3, "a name used twice is one parameter: %d", qsql_bind_parameter_count(st));
    CHECK(strcmp(qsql_bind_parameter_name(st, 1), "a") == 0 && strcmp(qsql_bind_parameter_name(st, 2), "b") == 0 && strcmp(qsql_bind_parameter_name(st, 3), "c") == 0, "names");
    CHECK(qsql_bind_parameter_index(st, ":a") == 1 && qsql_bind_parameter_index(st, "@a") == 1 && qsql_bind_parameter_index(st, "a") == 1, "a");
    CHECK(qsql_bind_parameter_index(st, "$b") == 2 && qsql_bind_parameter_index(st, "c") == 3 && qsql_bind_parameter_index(st, "d") == 0, "b, c, d");
    EXPECT(db, qsql_bind_int64(st, qsql_bind_parameter_index(st, "a"), 40), QSQL_OK);
    EXPECT(db, qsql_bind_int64(st, qsql_bind_parameter_index(st, "b"), 2), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ERROR);
    CHECK(strstr(qsql_errmsg(db), ":c is not bound") != NULL, "%s", qsql_errmsg(db));
    EXPECT(db, qsql_bind_text(st, 3, "x", -1), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ROW);
    CHECK(qsql_column_int64(st, 0) == 42 && strcmp(qsql_column_text(st, 1, NULL), "x") == 0 && qsql_column_int64(st, 2) == 40 && qsql_column_int64(st, 3) == 40, "values");
    qsql_finalize(st);
    /* ?2 and $2 are numbers; names and numbers do not mix */
    EXPECT(db, qsql_prepare(db, "SELECT ?2, ?1", -1, &st), QSQL_OK);
    CHECK(qsql_bind_parameter_count(st) == 2 && qsql_bind_parameter_name(st, 1) == NULL, "numbered");
    qsql_finalize(st);
    EXPECT(db, qsql_prepare(db, "SELECT :a, ?", -1, &st), QSQL_ERROR);
}

static void rowids(qsql *db) {
    EXPECT(db, qsql_exec(db, "CREATE TABLE r (id INTEGER PRIMARY KEY, x INTEGER)"), QSQL_OK);
    qsql_stmt *ins = NULL, *q = NULL;
    EXPECT(db, qsql_prepare(db, "INSERT INTO r (x) VALUES (?)", -1, &ins), QSQL_OK);
    for (int i = 1; i <= 3; i++) {
        qsql_reset(ins);
        qsql_bind_int64(ins, 1, i * 10);
        EXPECT(db, qsql_step(ins), QSQL_DONE);
        CHECK(qsql_stmt_last_insert_rowid(ins) == i && qsql_last_insert_rowid(db) == i, "row %d: %lld", i, (long long)qsql_last_insert_rowid(db));
    }
    EXPECT(db, qsql_exec(db, "INSERT INTO r VALUES (100, 1)"), QSQL_OK);
    CHECK(qsql_last_insert_rowid(db) == 100, "%lld", (long long)qsql_last_insert_rowid(db));
    EXPECT(db, qsql_exec(db, "UPDATE r SET x = x + 1 WHERE id < 3"), QSQL_OK);
    CHECK(qsql_changes(db) == 2 && qsql_last_insert_rowid(db) == 100, "an UPDATE: %lld changes", (long long)qsql_changes(db));
    /* SQL sees the same counts */
    EXPECT(db, qsql_prepare(db, "SELECT changes(), last_insert_rowid()", -1, &q), QSQL_OK);
    EXPECT(db, qsql_step(q), QSQL_ROW);
    CHECK(qsql_column_int64(q, 0) == 2 && qsql_column_int64(q, 1) == 100, "changes() %lld, last_insert_rowid() %lld", (long long)qsql_column_int64(q, 0), (long long)qsql_column_int64(q, 1));
    qsql_finalize(q);
    int64_t total = qsql_total_changes(db);
    EXPECT(db, qsql_exec(db, "DELETE FROM r WHERE id > 1"), QSQL_OK);
    CHECK(qsql_changes(db) == 3 && qsql_total_changes(db) == total + 3, "a DELETE: %lld, total %lld", (long long)qsql_changes(db), (long long)qsql_total_changes(db));
    /* a SELECT leaves them */
    EXPECT(db, qsql_exec(db, "SELECT * FROM r"), QSQL_OK);
    CHECK(qsql_changes(db) == 3, "%lld", (long long)qsql_changes(db));
    qsql_finalize(ins);
}

struct interrupter {
    qsql *db;
    int after_ms;
};

static void interrupt_later(void *p) {
    struct interrupter *it = (struct interrupter *)p;
    sleep_ms(it->after_ms);
    qsql_interrupt(it->db);
}

static void interrupts(void) {
    qsql *db = open_db("interrupt.qsql", 1);
    EXPECT(db, qsql_exec(db, "CREATE TABLE big (x INTEGER PRIMARY KEY); "
                             "INSERT INTO big SELECT value FROM generate_series(1, 3000)"),
           QSQL_OK);
    qsql_stmt *st = NULL;
    /* (a join of tables is not stopped yet: the engine looks at the interrupt where rows are
       made, as by generate_series and recursive WITH) */
    EXPECT(db, qsql_prepare(db, "SELECT sum(value) FROM generate_series(1, 20000000)", -1, &st), QSQL_OK);
    struct interrupter it = {db, 100};
    job_t j = {interrupt_later, &it};
    thread_t t;
    start_thread(&t, &j);
    EXPECT(db, qsql_step(st), QSQL_INTERRUPT);
    join_thread(t);
    CHECK(strcmp(qsql_errname(qsql_stmt_errcode(st)), "QSQL_INTERRUPT") == 0 && strcmp(qsql_stmt_errmsg(st), "interrupted") == 0, "%s", qsql_stmt_errmsg(st));
    qsql_finalize(st);
    /* the next call runs */
    CHECK(count(db, "SELECT count(*) FROM big") == 3000, "the next call runs");

    /* a write stopped in a transaction: what it wrote goes, the transaction stays */
    EXPECT(db, qsql_exec(db, "CREATE TABLE copy (x INTEGER)"), QSQL_OK);
    EXPECT(db, qsql_begin(db), QSQL_OK);
    EXPECT(db, qsql_exec(db, "INSERT INTO copy VALUES (-1)"), QSQL_OK);
    start_thread(&t, &j);
    EXPECT(db, qsql_exec(db, "INSERT INTO copy SELECT value FROM generate_series(1, 20000000) WHERE value % 100000 = 0"), QSQL_INTERRUPT);
    join_thread(t);
    CHECK(qsql_in_transaction(db) == 1, "the transaction is still open");
    qsql_stmt *c = NULL;
    qsql_prepare(db, "SELECT count(*) FROM copy", -1, &c);
    CHECK(qsql_step(c) == QSQL_ROW && qsql_column_int64(c, 0) == 1, "only the row before: %lld", (long long)qsql_column_int64(c, 0));
    qsql_finalize(c);
    EXPECT(db, qsql_commit(db), QSQL_OK);
    qsql_close(db);
}

static void in_memory(void) {
    qsql *a = NULL, *b = NULL;
    CHECK(qsql_open(":memory:", NULL, &a, NULL) == QSQL_OK && qsql_open(":memory:", NULL, &b, NULL) == QSQL_OK, "open");
    EXPECT(a, qsql_exec(a, "CREATE TABLE m (x INTEGER); INSERT INTO m VALUES (1), (2)"), QSQL_OK);
    qsql_stmt *st = NULL;
    EXPECT(a, qsql_prepare(a, "SELECT count(*) FROM m", -1, &st), QSQL_OK);
    CHECK(qsql_step(st) == QSQL_ROW && qsql_column_int64(st, 0) == 2, "a has its rows");
    qsql_finalize(st);
    EXPECT(b, qsql_exec(b, "SELECT * FROM m"), QSQL_ERROR);
    CHECK(strstr(qsql_errmsg(b), "no such table") != NULL, "b has another database: %s", qsql_errmsg(b));
    qsql_close(a);
    qsql_close(b);
}

static int64_t pragma(qsql *db, const char *sql) {
    qsql_stmt *st = NULL;
    int64_t v = -1;
    if (qsql_prepare(db, sql, -1, &st) == QSQL_OK && qsql_step(st) == QSQL_ROW)
        v = qsql_column_int64(st, 0);
    qsql_finalize(st);
    return v;
}

static void settings_per_handle(void) {
    qsql *a = open_db("fk.qsql", 1), *b = open_db("fk.qsql", 1);
    EXPECT(a, qsql_exec(a, "CREATE TABLE p (id INTEGER PRIMARY KEY); CREATE TABLE ch (pid INTEGER REFERENCES p (id)); INSERT INTO p VALUES (1)"), QSQL_OK);
    CHECK(pragma(a, "PRAGMA foreign_keys") == 1 && pragma(b, "PRAGMA foreign_keys") == 1, "on when opened");
    EXPECT(a, qsql_exec(a, "PRAGMA foreign_keys = OFF"), QSQL_OK);
    CHECK(pragma(a, "PRAGMA foreign_keys") == 0 && pragma(b, "PRAGMA foreign_keys") == 1, "off for a alone");
    EXPECT(a, qsql_exec(a, "INSERT INTO ch VALUES (99)"), QSQL_OK);
    EXPECT(b, qsql_exec(b, "INSERT INTO ch VALUES (98)"), QSQL_CONSTRAINT);
    CHECK(qsql_extended_errcode(b) == QSQL_CONSTRAINT_FOREIGNKEY && strcmp(qsql_errmsg(b), "FOREIGN KEY constraint failed") == 0, "%s", qsql_errmsg(b));
    EXPECT(b, qsql_exec(b, "INSERT INTO ch VALUES (1)"), QSQL_OK);
    qsql_close(a);
    qsql_close(b);
}

static void savepoints(qsql *db) {
    EXPECT(db, qsql_exec(db, "CREATE TABLE sp (x INTEGER)"), QSQL_OK);
    EXPECT(db, qsql_exec(db, "BEGIN; INSERT INTO sp VALUES (1); SAVEPOINT a; INSERT INTO sp VALUES (2); "
                             "SAVEPOINT b; INSERT INTO sp VALUES (3); ROLLBACK TO a; INSERT INTO sp VALUES (4); RELEASE a"),
           QSQL_OK);
    CHECK(qsql_in_transaction(db) == 1, "RELEASE of a savepoint inside BEGIN keeps the transaction");
    EXPECT(db, qsql_commit(db), QSQL_OK);
    CHECK(count(db, "SELECT count(*) FROM sp") == 2 && pragma(db, "SELECT sum(x) FROM sp") == 5, "1 and 4 are left");
    /* outside a transaction SAVEPOINT begins one, which its RELEASE commits */
    EXPECT(db, qsql_exec(db, "SAVEPOINT outer_one; INSERT INTO sp VALUES (10)"), QSQL_OK);
    CHECK(qsql_in_transaction(db) == 1, "begun");
    EXPECT(db, qsql_exec(db, "RELEASE outer_one"), QSQL_OK);
    CHECK(qsql_in_transaction(db) == 0 && pragma(db, "SELECT sum(x) FROM sp") == 15, "committed");
    EXPECT(db, qsql_exec(db, "ROLLBACK TO nowhere"), QSQL_TRANSACTION);
}

/* ---- functions given to SQL ---- */

static int destroyed = 0;
static void count_destroy(void *p) { (void)p; destroyed++; }

static void twice(qsql_context *ctx, int argc, qsql_value **argv) {
    (void)argc;
    switch (qsql_value_type(argv[0])) {
    case QSQL_INTEGER: qsql_result_int64(ctx, 2 * qsql_value_int64(argv[0])); break;
    case QSQL_REAL: qsql_result_double(ctx, 2 * qsql_value_double(argv[0])); break;
    case QSQL_NULL: qsql_result_null(ctx); break;
    default: qsql_result_error(ctx, "twice() takes a number", -1);
    }
}

/* joins its arguments' texts and JSON, and says how many it got */
static void joined(qsql_context *ctx, int argc, qsql_value **argv) {
    char out[256];
    size_t at = (size_t)snprintf(out, sizeof out, "%d:", argc);
    for (int i = 0; i < argc && at < sizeof out; i++) {
        size_t n = 0;
        const char *t = qsql_value_type(argv[i]) == QSQL_TEXT ? qsql_value_text(argv[i], &n) : qsql_value_json(argv[i], &n);
        at += (size_t)snprintf(out + at, sizeof out - at, "%.*s|", (int)n, t);
    }
    qsql_result_text(ctx, out, -1);
}

static void vector_sum(qsql_context *ctx, int argc, qsql_value **argv) {
    (void)argc;
    size_t dim = 0;
    const float *v = qsql_value_vector(argv[0], &dim);
    float sum = 0;
    for (size_t i = 0; i < dim; i++)
        sum += v[i];
    float out[2] = {sum, (float)dim};
    qsql_result_vector(ctx, out, 2);
}

/* uses the database the statement runs on: refused */
static void reentering(qsql_context *ctx, int argc, qsql_value **argv) {
    (void)argc, (void)argv;
    qsql *db = (qsql *)qsql_user_data(ctx);
    int exec = qsql_exec(db, "SELECT 1");
    int close = qsql_close(db);
    char out[64];
    snprintf(out, sizeof out, "%s %s", qsql_errname(exec), qsql_errname(close));
    qsql_result_text(ctx, out, -1);
}

static void functions(qsql *db) {
    EXPECT(db, qsql_create_function(db, "twice", 1, twice, NULL, count_destroy), QSQL_OK);
    EXPECT(db, qsql_create_function(db, "joined", -1, joined, NULL, NULL), QSQL_OK);
    EXPECT(db, qsql_create_function(db, "vsum", 1, vector_sum, NULL, NULL), QSQL_OK);
    EXPECT(db, qsql_create_function(db, "reentering", 0, reentering, db, NULL), QSQL_OK);
    qsql_stmt *st = NULL;
    EXPECT(db, qsql_prepare(db, "SELECT twice(21), twice(1.25), twice(NULL), joined(), joined('a', 1, [1.5, 2], json('{\"k\": true}')), vsum(?)", -1, &st), QSQL_OK);
    float v[3] = {1, 2, 3.5f};
    qsql_bind_vector(st, 1, v, 3);
    EXPECT(db, qsql_step(st), QSQL_ROW);
    size_t dim = 0;
    const float *sum = qsql_column_vector(st, 5, &dim);
    CHECK(qsql_column_int64(st, 0) == 42 && qsql_column_double(st, 1) == 2.5 && qsql_column_type(st, 2) == QSQL_NULL, "twice");
    CHECK(strcmp(qsql_column_text(st, 3, NULL), "0:") == 0, "%s", qsql_column_text(st, 3, NULL));
    CHECK(strcmp(qsql_column_text(st, 4, NULL), "4:a|1|[1.5,2.0]|{\"k\":true}|") == 0, "%s", qsql_column_text(st, 4, NULL));
    CHECK(dim == 2 && sum[0] == 6.5f && sum[1] == 3.0f, "vsum");
    qsql_finalize(st);
    /* an error it reports, and the wrong number of arguments */
    EXPECT(db, qsql_exec(db, "SELECT twice('x')"), QSQL_ERROR);
    CHECK(strstr(qsql_errmsg(db), "twice() takes a number") != NULL, "%s", qsql_errmsg(db));
    EXPECT(db, qsql_exec(db, "SELECT twice(1, 2)"), QSQL_ERROR);
    /* in a table's statements too, through another handle of the same database */
    qsql *other = open_db("c.qsql", 0.2);
    EXPECT(other, qsql_exec(other, "CREATE TABLE f (x INTEGER); INSERT INTO f VALUES (twice(5))"), QSQL_OK);
    CHECK(count(other, "SELECT x FROM f") == 10, "a value written by the function");
    qsql_close(other);
    /* the handle the statement runs on cannot be used from inside it */
    EXPECT(db, qsql_prepare(db, "SELECT reentering()", -1, &st), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ROW);
    CHECK(strcmp(qsql_column_text(st, 0, NULL), "QSQL_MISUSE QSQL_MISUSE") == 0, "%s", qsql_column_text(st, 0, NULL));
    qsql_finalize(st);
    /* replaced, then taken back: its data is destroyed each time */
    EXPECT(db, qsql_create_function(db, "twice", 1, twice, NULL, count_destroy), QSQL_OK);
    CHECK(destroyed == 1, "replaced: %d", destroyed);
    EXPECT(db, qsql_create_function(db, "twice", 1, NULL, NULL, NULL), QSQL_OK);
    CHECK(destroyed == 2, "taken back: %d", destroyed);
    EXPECT(db, qsql_exec(db, "SELECT twice(1)"), QSQL_ERROR);
    /* a failed call destroys it too */
    EXPECT(db, qsql_create_function(db, "", 1, twice, NULL, count_destroy), QSQL_ERROR);
    CHECK(destroyed == 3, "failed: %d", destroyed);
}

/* ---- aggregates and collations given to SQL ---- */

/* the sum of the integers of a group, and how many rows came; over a window too */
typedef struct { int64_t sum, rows; } total_t;
static int finals = 0;

static void total_step(qsql_context *ctx, int argc, qsql_value **argv) {
    (void)argc;
    total_t *t = (total_t *)qsql_aggregate_context(ctx, sizeof(total_t));
    if (qsql_value_type(argv[0]) == QSQL_TEXT) {
        qsql_result_error(ctx, "tally() takes numbers", -1);
        return;
    }
    t->sum += qsql_value_int64(argv[0]);
    t->rows++;
}

static void total_inverse(qsql_context *ctx, int argc, qsql_value **argv) {
    (void)argc;
    total_t *t = (total_t *)qsql_aggregate_context(ctx, sizeof(total_t));
    t->sum -= qsql_value_int64(argv[0]);
    t->rows--;
}

static void total_value(qsql_context *ctx) {
    total_t *t = (total_t *)qsql_aggregate_context(ctx, sizeof(total_t));
    qsql_result_int64(ctx, t->sum);
}

static void total_final(qsql_context *ctx) {
    finals++;
    total_t *t = (total_t *)qsql_aggregate_context(ctx, 0);
    if (t == NULL)
        qsql_result_null(ctx); /* no row came */
    else
        qsql_result_int64(ctx, t->sum * 1000 + t->rows);
}

static int reversed(void *data, const char *a, size_t na, const char *b, size_t nb) {
    (void)data;
    int c = memcmp(a, b, na < nb ? na : nb);
    if (c == 0)
        c = na < nb ? -1 : na > nb;
    return -c;
}

static void aggregates(qsql *db) {
    EXPECT(db, qsql_exec(db, "CREATE TABLE ag (g TEXT, n INTEGER); INSERT INTO ag VALUES ('a', 1), ('b', 2), ('a', 3), ('b', 4), ('c', 5)"), QSQL_OK);
    EXPECT(db, qsql_create_aggregate(db, "tally", 1, total_step, total_final, NULL, NULL, NULL, count_destroy), QSQL_OK);
    CHECK(count(db, "SELECT tally(n) FROM ag WHERE g = 'a'") == 4002, "one group");
    CHECK(count(db, "SELECT sum(t) FROM (SELECT g, tally(n) AS t FROM ag GROUP BY g HAVING tally(n) % 1000 = 2)") == 4002 + 6002, "groups");
    CHECK(count(db, "SELECT tally(DISTINCT n % 2) FROM ag") == 1002, "DISTINCT");
    CHECK(count(db, "SELECT tally(n) IS NULL FROM ag WHERE g = 'z'") == 1, "no row");
    /* a plain aggregate is refused over a window */
    EXPECT(db, qsql_exec(db, "SELECT tally(n) OVER () FROM ag"), QSQL_ERROR);
    CHECK(strstr(qsql_errmsg(db), "tally() may not be used as a window function") != NULL, "%s", qsql_errmsg(db));
    /* an error of step fails the statement; every group begun is given to final all the same */
    EXPECT(db, qsql_exec(db, "INSERT INTO ag VALUES ('d', 1), ('d', 2)"), QSQL_OK);
    finals = 0;
    EXPECT(db, qsql_exec(db, "SELECT tally(CASE WHEN g = 'd' AND n = 2 THEN 'x' ELSE n END) FROM ag GROUP BY g"), QSQL_ERROR);
    CHECK(strstr(qsql_errmsg(db), "tally(): tally() takes numbers") != NULL, "%s", qsql_errmsg(db));
    CHECK(finals == 4, "finals of a failed statement: %d", finals);
    EXPECT(db, qsql_exec(db, "DELETE FROM ag WHERE g = 'd'"), QSQL_OK);

    /* with value and inverse a window function too */
    destroyed = 0;
    EXPECT(db, qsql_create_aggregate(db, "tally", 1, total_step, total_final, total_value, total_inverse, NULL, count_destroy), QSQL_OK);
    CHECK(destroyed == 1, "replaced: %d", destroyed);
    qsql_stmt *st = NULL;
    EXPECT(db, qsql_prepare(db, "SELECT tally(n) OVER (ORDER BY n ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM ag ORDER BY n", -1, &st), QSQL_OK);
    int64_t want[5] = {3, 6, 9, 12, 9}, i = 0;
    while (qsql_step(st) == QSQL_ROW) {
        CHECK(i < 5 && qsql_column_int64(st, 0) == want[i], "row %lld: %lld", (long long)i, (long long)qsql_column_int64(st, 0));
        i++;
    }
    CHECK(i == 5, "%lld rows", (long long)i);
    qsql_finalize(st);
    CHECK(count(db, "SELECT tally(n) FROM ag") == 15005, "without OVER");
    /* value without inverse is no window function: refused, its data destroyed */
    EXPECT(db, qsql_create_aggregate(db, "half", 1, total_step, total_final, total_value, NULL, NULL, count_destroy), QSQL_MISUSE);
    CHECK(destroyed == 2, "refused: %d", destroyed);
    EXPECT(db, qsql_create_aggregate(db, "tally", 1, NULL, NULL, NULL, NULL, NULL, NULL), QSQL_OK);
    CHECK(destroyed == 3, "taken back: %d", destroyed);
    EXPECT(db, qsql_exec(db, "SELECT tally(n) FROM ag"), QSQL_ERROR);

    /* a collation: in queries, not in a column's declaration */
    EXPECT(db, qsql_create_collation(db, "rev", reversed, NULL, count_destroy), QSQL_OK);
    EXPECT(db, qsql_prepare(db, "SELECT group_concat(g, '' ORDER BY g COLLATE rev), count(DISTINCT g COLLATE rev), 'a' > 'b' COLLATE REV FROM ag", -1, &st), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ROW);
    CHECK(strcmp(qsql_column_text(st, 0, NULL), "cbbaa") == 0, "%s", qsql_column_text(st, 0, NULL));
    CHECK(qsql_column_int64(st, 1) == 3 && qsql_column_int64(st, 2) == 1, "compared by it");
    qsql_finalize(st);
    EXPECT(db, qsql_exec(db, "CREATE TABLE bad (x TEXT COLLATE rev)"), QSQL_ERROR);
    CHECK(strstr(qsql_errmsg(db), "would need another file format") != NULL, "%s", qsql_errmsg(db));
    EXPECT(db, qsql_create_collation(db, "rev", NULL, NULL, NULL), QSQL_OK);
    CHECK(destroyed == 4, "collation taken back: %d", destroyed);
    EXPECT(db, qsql_exec(db, "SELECT 1 ORDER BY 1 COLLATE rev"), QSQL_ERROR);
    CHECK(strstr(qsql_errmsg(db), "no such collation sequence: rev") != NULL, "%s", qsql_errmsg(db));
    CHECK(qsql_aggregate_context(NULL, 8) == NULL, "no context");
}

/* statements outlive their handle: rows held stay readable, nothing else works */
static void after_close(void) {
    qsql *db = open_db("after.qsql", 1);
    EXPECT(db, qsql_exec(db, "CREATE TABLE a (x INTEGER); INSERT INTO a VALUES (1), (2)"), QSQL_OK);
    qsql_stmt *st = NULL, *never = NULL;
    EXPECT(db, qsql_prepare(db, "SELECT x FROM a ORDER BY x", -1, &st), QSQL_OK);
    EXPECT(db, qsql_prepare(db, "SELECT x FROM a", -1, &never), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ROW);
    qsql_close(db);
    CHECK(qsql_column_int64(st, 0) == 1, "the current row");
    CHECK(qsql_step(st) == QSQL_ROW && qsql_column_int64(st, 0) == 2, "the rows already computed");
    CHECK(qsql_step(st) == QSQL_DONE, "done");
    CHECK(qsql_reset(st) == QSQL_OK && qsql_step(st) == QSQL_MISUSE, "running again needs the database");
    CHECK(strstr(qsql_stmt_errmsg(st), "closed") != NULL, "%s", qsql_stmt_errmsg(st));
    CHECK(qsql_step(never) == QSQL_MISUSE, "never stepped");
    qsql_finalize(st);
    qsql_finalize(never);

    /* the file was closed with the last handle: it opens again */
    db = open_db("after.qsql", 1);
    CHECK(count(db, "SELECT count(*) FROM a") == 2, "reopened");
    qsql_close(db);
}

static void retrieval(qsql *db, const char *url) {
    EXPECT(db, qsql_exec(db, "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT); "
                             "CREATE RETRIEVAL INDEX notes_ri ON notes (body); "
                             "INSERT INTO notes VALUES (1, '颱風來襲時停班停課的標準'), (2, '年假的計算方式'), (3, '颱風假是否扣薪')"),
           QSQL_OK);
    qsql_stmt *st = NULL;
    EXPECT(db, qsql_prepare(db, "SELECT id, score FROM retrieve(notes_ri, text => ?) LIMIT 5", -1, &st), QSQL_OK);
    EXPECT(db, qsql_bind_text(st, 1, "颱風", -1), QSQL_OK);
    EXPECT(db, qsql_step(st), QSQL_ROW);
    int64_t first = qsql_column_int64(st, 0);
    CHECK(first == 1 || first == 3, "%lld", (long long)first);
    CHECK(qsql_column_type(st, 1) == QSQL_REAL && qsql_column_double(st, 1) > 0, "score");
    const char *info = qsql_stmt_info(st);
    CHECK(info && strstr(info, "\"strategy\""), "%s", info ? info : "(null)");
    int rows = 1;
    while (qsql_step(st) == QSQL_ROW)
        rows++;
    CHECK(rows == 2, "%d rows", rows);
    qsql_finalize(st);

    /* a model behind HTTP, registered for the database */
    EXPECT(db, qsql_register_http_embedder(db, "m", 0, "http://127.0.0.1:1/v1/embeddings", NULL), QSQL_ERROR);
    qsql_http_options h;
    qsql_http_options_init(&h);
    h.timeout = -1;
    EXPECT(db, qsql_register_http_embedder(db, "m", 4, "http://127.0.0.1:1/v1/embeddings", &h), QSQL_ERROR);
    if (url == NULL)
        return;
    const char *names[1] = {"X-Test"}, *vals[1] = {"yes"};
    qsql_http_options_init(&h);
    h.header_names = names, h.header_values = vals, h.header_count = 1;
    h.timeout = 5;
    EXPECT(db, qsql_register_http_embedder(db, "m", 4, url, &h), QSQL_OK);
    EXPECT(db, qsql_exec(db, "CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT); "
                             "CREATE RETRIEVAL INDEX docs_ri ON docs (body) EMBED WITH 'm'; "
                             "INSERT INTO docs VALUES (1, 'alpha'), (2, 'beta')"),
           QSQL_OK);
    EXPECT(db, qsql_prepare(db, "SELECT id FROM retrieve(docs_ri, text => ?, mode => 'dense') LIMIT 1", -1, &st), QSQL_OK);
    qsql_bind_text(st, 1, "beta", -1);
    EXPECT(db, qsql_step(st), QSQL_ROW);
    CHECK(qsql_column_int64(st, 0) == 2, "the model's nearest: %lld", (long long)qsql_column_int64(st, 0));
    qsql_finalize(st);
}

int main(int argc, char **argv) {
    if (argc == 3 && strcmp(argv[1], "open") == 0) {
        qsql *db = NULL;
        char *err = NULL;
        int rc = qsql_open(argv[2], NULL, &db, &err);
        printf("%s %s\n", qsql_errname(rc), err ? err : "");
        qsql_free(err);
        qsql_close(db);
        return 0;
    }
    if (argc < 2) {
        printf("usage: api_test DIR [EMBEDDINGS_URL] | api_test open FILE\n");
        return 2;
    }
    snprintf(dir, sizeof dir, "%s", argv[1]);
    /* what was printed is there if the program is stopped */
    setvbuf(stdout, NULL, _IONBF, 0);
    version();
    opening();
    qsql *db = open_db("c.qsql", 0.2);
    if (db == NULL)
        return 1;
    values(db);
    errors(db);
    transactions(db);
    threads(db);
    retrieval(db, argc > 2 ? argv[2] : NULL);
    named_parameters(db);
    rowids(db);
    savepoints(db);
    functions(db);
    aggregates(db);
    qsql_close(db);
    after_close();
    interrupts();
    in_memory();
    settings_per_handle();
    printf("%d checks, %d failed\n", checks, failures);
    return failures ? 1 : 0;
}
