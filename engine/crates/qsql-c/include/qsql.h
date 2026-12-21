/*
 * qsql.h: the C interface of Qsql, an embedded database of tables, full text and vectors in
 * one file.
 *
 * Link against the shared library (qsql.dll with its import library qsql.dll.lib on Windows,
 * libqsql.so on Linux, libqsql.dylib on macOS) or the static one (qsql.lib, libqsql.a; it
 * needs the system libraries `cargo rustc -p qsql-c -- --print native-static-libs` names).
 *
 *     qsql *db;
 *     char *err = NULL;
 *     if (qsql_open("app.qsql", NULL, &db, &err) != QSQL_OK) { puts(err); qsql_free(err); return 1; }
 *     qsql_exec(db, "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, body TEXT)");
 *     qsql_stmt *st;
 *     qsql_prepare(db, "SELECT id, body FROM t WHERE id > ?", -1, &st);
 *     qsql_bind_int64(st, 1, 10);
 *     while (qsql_step(st) == QSQL_ROW)
 *         printf("%lld %s\n", (long long)qsql_column_int64(st, 0), qsql_column_text(st, 1, NULL));
 *     qsql_finalize(st);
 *     qsql_close(db);
 *
 * Rules that hold for every function
 * ----------------------------------
 *
 * Results. A function that can fail returns an int: QSQL_OK (or QSQL_ROW / QSQL_DONE from
 * qsql_step) on success, a QSQL_* error code otherwise. The message of a failure is read with
 * qsql_errmsg(db) (and, for a call on a statement, also qsql_stmt_errmsg(stmt)).
 *
 * Text. Every string given to Qsql is UTF-8; text that is not is refused with QSQL_ERROR.
 * Every string Qsql gives back is UTF-8 and ends with a NUL byte; a TEXT value may also hold
 * NUL bytes inside it, so read its length where a function offers it.
 *
 * Memory. Qsql copies whatever it is given: a string, blob or vector passed to a function
 * may be freed or changed as soon as the function returns. What Qsql gives back belongs to
 * Qsql, and how long it stays valid is said at each function. Only what a function says is
 * the caller's (the message of qsql_open) is freed by the caller, with qsql_free, never with
 * the C library's free. Handles are freed by qsql_close and qsql_finalize, each exactly once.
 * Running out of memory ends the process.
 *
 * Panics. A defect inside Qsql never unwinds into the caller: the call returns
 * QSQL_INTERNAL with a message, and the handle stays usable where it can.
 *
 * Threads. See "Threads and transactions" below qsql_open.
 */
#ifndef QSQL_H
#define QSQL_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(_WIN32) && !defined(QSQL_STATIC)
#define QSQL_API __declspec(dllimport)
#else
#define QSQL_API
#endif

/* The version this header describes. qsql_version() says which library is linked. */
#define QSQL_VERSION "0.14.0"
#define QSQL_VERSION_NUMBER 14000 /* major * 1000000 + minor * 1000 + patch */

/* ---- result codes ---- */

#define QSQL_OK 0
#define QSQL_ERROR 1       /* the statement or its input is wrong: syntax, an unknown table or
                              column, a comparison of the wrong types, a model that is not
                              registered, an error a function given to SQL reports */
#define QSQL_CONSTRAINT 2  /* a PRIMARY KEY, UNIQUE, NOT NULL, CHECK or FOREIGN KEY is violated, a
                              value does not fit its column's type, or a trigger said RAISE */
#define QSQL_BUSY 3        /* another handle held the write transaction longer than the busy
                              timeout, or another process has the file open */
#define QSQL_TRANSACTION 4 /* COMMIT or ROLLBACK without a transaction, BEGIN inside one */
#define QSQL_STORAGE 5     /* the file could not be read or written */
#define QSQL_CORRUPT 6     /* what was read from the file is not what was written to it */
#define QSQL_MISUSE 7      /* a call this interface does not allow: a NULL handle, a statement of
                              a closed database, a statement used by two threads at once, a step
                              after QSQL_DONE without qsql_reset, a bind after a step */
#define QSQL_RANGE 8       /* a parameter index that the statement does not have */
#define QSQL_INTERNAL 9    /* a defect in Qsql (a Rust panic, caught at the boundary) */
#define QSQL_INTERRUPT 10  /* the call was stopped by qsql_interrupt */
#define QSQL_ROW 100       /* qsql_step: a row is ready */
#define QSQL_DONE 101      /* qsql_step: no more rows */

/* What kind of constraint a QSQL_CONSTRAINT is (qsql_extended_errcode): the result code in the
   low byte, the kind above it. A trigger's RAISE gives QSQL_CONSTRAINT alone. */
#define QSQL_CONSTRAINT_UNIQUE (QSQL_CONSTRAINT | (1 << 8))     /* PRIMARY KEY or UNIQUE */
#define QSQL_CONSTRAINT_NOTNULL (QSQL_CONSTRAINT | (2 << 8))
#define QSQL_CONSTRAINT_CHECK (QSQL_CONSTRAINT | (3 << 8))
#define QSQL_CONSTRAINT_FOREIGNKEY (QSQL_CONSTRAINT | (4 << 8))
#define QSQL_CONSTRAINT_DATATYPE (QSQL_CONSTRAINT | (5 << 8))   /* a value the column's type cannot
                                                                   hold, a vector of the wrong size */

/* The name of a result code or an extended one, such as "QSQL_BUSY" or
   "QSQL_CONSTRAINT_UNIQUE"; "QSQL_UNKNOWN" for a number that is none. A static string. */
QSQL_API const char *qsql_errname(int code);

/* ---- value types (qsql_column_type) ---- */

#define QSQL_NULL 0
#define QSQL_INTEGER 1 /* 64-bit signed */
#define QSQL_REAL 2    /* double */
#define QSQL_TEXT 3    /* UTF-8 */
#define QSQL_BLOB 4    /* bytes */
#define QSQL_VECTOR 5  /* float32 components */
#define QSQL_JSON 6    /* a JSON value: object, array, string, number, boolean or null */
#define QSQL_BOOLEAN 7

/* ---- version ---- */

/* The version of the linked library, such as "0.14.0". A static string. */
QSQL_API const char *qsql_version(void);
/* The same as a number, as QSQL_VERSION_NUMBER. */
QSQL_API int qsql_version_number(void);

/* Free a string Qsql handed to the caller (only the message of qsql_open). NULL is allowed. */
QSQL_API void qsql_free(void *p);

/* ---- opening and closing ---- */

typedef struct qsql qsql;
typedef struct qsql_stmt qsql_stmt;

/* How qsql_open opens a database. Fill one with qsql_options_init, then change fields; the
   size field lets a later library add fields without breaking programs built against this
   header. */
typedef struct qsql_options {
    size_t size;               /* sizeof(qsql_options), set by qsql_options_init */
    int create;                /* 1 (default): make the file if it is not there; 0: that is an error */
    const char *memory_budget; /* how much memory the open database may keep: bytes as digits, a
                                  size such as "512M" or "4G", or "unlimited"; NULL for the default
                                  (1 GiB, or a quarter of the machine's memory where that is less),
                                  or for what the database has when the file is open already */
    const char *analyzer;      /* how a new file's text is cut into terms: NULL or "zh_tw"
                                  (default), "cjk_bigram" */
    double busy_timeout;       /* seconds a write waits for another handle's transaction before it
                                  fails with QSQL_BUSY; a negative number for the default, 5 */
    int background;            /* 1 (default): a thread of the database embeds the rows of ASYNC
                                  retrieval indexes; 0: only `SELECT embed_pending()` does */
    int keep_free_pages;       /* 0 (default): a file of which a tenth is free is made smaller when
                                  the last handle that wrote to it closes; 1: left at its size */
} qsql_options;

QSQL_API void qsql_options_init(qsql_options *options);

/*
 * Open the database file at `path` (UTF-8). `options` may be NULL for the defaults. The path
 * ":memory:" opens a database of this handle's own in memory, gone when the handle is closed
 * (every such handle has another).
 *
 * On success *db is the new handle and QSQL_OK is returned. On failure *db is NULL, and when
 * `errmsg` is not NULL *errmsg is the message, which the caller frees with qsql_free (set to
 * NULL on success). QSQL_BUSY: another process has the file open.
 *
 * A file has one opener among processes. Within one process, opening a file that is already
 * open gives a new handle to the same open database: open it once per thread, per worker, per
 * request, as is convenient. The options of the first handle are the database's; opening it
 * again with another memory_budget (one that is named), background or keep_free_pages fails
 * with QSQL_ERROR (busy_timeout and analyzer of a later handle are not used). The file is
 * closed, with a checkpoint, when the last handle to it is closed.
 *
 * Threads and transactions
 * ------------------------
 *
 * A handle is a session. A write transaction (qsql_begin, or BEGIN in SQL) belongs to the
 * handle that began it, not to a thread: any thread may continue, commit or roll it back
 * through that handle, and the statements of other handles never run inside it. A write
 * through another handle waits for it to end (up to busy_timeout, then QSQL_BUSY); a read
 * through another handle sees what is committed and does not wait. A statement outside a
 * transaction that writes commits by itself.
 *
 * A handle may be used from any thread, and from several at once. Calls that may write
 * (qsql_exec, qsql_begin, qsql_commit, qsql_rollback, and the first qsql_step of a statement
 * that is not read-only) run one at a time on a handle: such a call waits while another
 * thread's call on the same handle runs. Reading statements of one handle run side by side.
 * A thread that ends does not end what it began: the handle's transaction stays open until
 * the handle commits it, rolls it back or is closed.
 *
 * A handle has the settings of a connection of its own: PRAGMA foreign_keys (on when the
 * handle is opened, unlike SQLite), recursive_triggers, defer_foreign_keys and query_only
 * hold for its statements and no other handle's, as do the counters of the SQL functions
 * changes(), total_changes() and last_insert_rowid(). qsql_interrupt stops its statements.
 *
 * A function given to SQL (qsql_create_function) runs inside the statement that calls it.
 * It may use other databases, but no handle of the database the statement runs on: a call
 * on the same handle returns QSQL_MISUSE (it would wait for itself), one on another handle
 * of that database QSQL_ERROR.
 *
 * A statement is used by one thread at a time; it may move to another thread between calls
 * (prepare and bind on one, step on another). Two threads calling into one statement at once
 * get QSQL_MISUSE on the second call. Its column values, names and messages are read by the
 * thread that uses it.
 */
QSQL_API int qsql_open(const char *path, const qsql_options *options, qsql **db, char **errmsg);

/*
 * Close a handle; NULL is allowed. An open transaction of this handle is rolled back. A call
 * on the handle running in another thread is waited for. Statements that are not finalized
 * stay valid objects to finalize, and every call that needs the database then returns
 * QSQL_MISUSE; their current row can still be read. Returns QSQL_OK, after which `db` must
 * not be used again; or QSQL_MISUSE, and nothing is closed, when called from a function that
 * a statement of this handle runs.
 */
QSQL_API int qsql_close(qsql *db);

/* ---- errors ---- */

/*
 * The result code and message of the calling thread's last call on `db` (or on one of its
 * statements): QSQL_OK and "not an error" after a call that succeeded. Each thread sees its
 * own: a binding that uses one handle from several threads reads the message of its own
 * failure. The message stays valid until the calling thread's next call on `db` or its
 * statements, or until `db` is closed.
 */
QSQL_API int qsql_errcode(qsql *db);
QSQL_API const char *qsql_errmsg(qsql *db);
/* The same code with its kind: QSQL_CONSTRAINT_UNIQUE and the others; any other code as it is. */
QSQL_API int qsql_extended_errcode(qsql *db);

/* ---- running SQL ---- */

/*
 * Run one or more statements separated by `;`, without parameters, and drop their rows.
 * Execution stops at the first error. Rows changed: qsql_changes.
 */
QSQL_API int qsql_exec(qsql *db, const char *sql);

/*
 * The rows the calling thread's most recent INSERT, UPDATE or DELETE on `db` changed, and
 * the row id of the last row an INSERT of that thread added (0 when there was none). A
 * statement that changes nothing (a SELECT) leaves both as they were. These are the calling
 * thread's; SQL's changes() and last_insert_rowid() count for the handle (the same thing
 * where one thread uses it).
 */
QSQL_API int64_t qsql_changes(qsql *db);
QSQL_API int64_t qsql_last_insert_rowid(qsql *db);
/* The rows every statement of the handle changed since it was opened (SQL's total_changes()). */
QSQL_API int64_t qsql_total_changes(qsql *db);

/* Stop what the handle runs now, from any thread: that call returns QSQL_INTERRUPT, and what
   its statement wrote is taken back (an open transaction stays open, with what came before).
   A call made later runs as usual. */
QSQL_API void qsql_interrupt(qsql *db);

/* ---- transactions ---- */

/* Begin a write transaction of this handle; QSQL_TRANSACTION if it has one already. */
QSQL_API int qsql_begin(qsql *db);
/* Commit durably. A commit that a model it needs fails leaves the transaction open (commit
   again or roll back); qsql_commit_or_rollback takes it back instead. */
QSQL_API int qsql_commit(qsql *db);
QSQL_API int qsql_rollback(qsql *db);
/* Commit; if the commit fails and leaves the transaction open, roll it back, and the message
   says so. For a binding's transaction(fn), whose caller cannot end the transaction. */
QSQL_API int qsql_commit_or_rollback(qsql *db);
/* 1 if this handle has a transaction open, 0 if not (and for a NULL handle). */
QSQL_API int qsql_in_transaction(qsql *db);

/* ---- statements ---- */

/*
 * Prepare `sql` (`nbytes` bytes, or up to its NUL byte when negative). Syntax errors are
 * reported here. On failure *stmt is NULL.
 *
 * A text may hold several statements separated by `;`: they run together at the first
 * qsql_step, in that order, and the rows read are those of the last one. Parameters are
 * written `?`, `$1, $2, ...` or `:name` (`@name`, `$name`), one way per text.
 */
QSQL_API int qsql_prepare(qsql *db, const char *sql, int64_t nbytes, qsql_stmt **stmt);

/* Free a statement; NULL is allowed. Always returns QSQL_OK. After this call `stmt` must
   not be used again. A statement may be finalized after its database was closed. */
QSQL_API int qsql_finalize(qsql_stmt *stmt);

/* The text the statement was prepared from; valid until it is finalized. */
QSQL_API const char *qsql_sql(qsql_stmt *stmt);
/* 1 if the statement does not write (a query, EXPLAIN), 0 if it may. */
QSQL_API int qsql_stmt_readonly(qsql_stmt *stmt);

/* The result code and message of the last call on this statement, as qsql_errmsg; the
   message is valid until the next call on the statement. */
QSQL_API int qsql_stmt_errcode(qsql_stmt *stmt);
QSQL_API int qsql_stmt_extended_errcode(qsql_stmt *stmt);
QSQL_API const char *qsql_stmt_errmsg(qsql_stmt *stmt);

/* ---- parameters ----
 *
 * Parameters are numbered from 1: `?` are 1, 2, ... in the order they appear, `$n` and `?n`
 * are n, named parameters are numbered in the order they first appear. A name written twice
 * is one parameter, and `:a`, `@a` and `$a` are the same one, `a`. Every parameter must be bound
 * before the first qsql_step (QSQL_ERROR names the one that is not). A value stays bound
 * across qsql_reset until it is bound again or qsql_clear_bindings. Binding after a
 * qsql_step and before qsql_reset is QSQL_MISUSE; an index the statement does not have is
 * QSQL_RANGE. Every value is copied.
 */
QSQL_API int qsql_bind_parameter_count(qsql_stmt *stmt);
/* The name of a named parameter without its `:`, `@` or `$` (NULL for `?` and `$n`, and for
   an index out of range); valid until the statement is finalized. */
QSQL_API const char *qsql_bind_parameter_name(qsql_stmt *stmt, int index);
/* The index of a named parameter, given with or without its prefix; 0 if there is none. */
QSQL_API int qsql_bind_parameter_index(qsql_stmt *stmt, const char *name);

QSQL_API int qsql_bind_null(qsql_stmt *stmt, int index);
QSQL_API int qsql_bind_int64(qsql_stmt *stmt, int index, int64_t value);
QSQL_API int qsql_bind_double(qsql_stmt *stmt, int index, double value);
QSQL_API int qsql_bind_bool(qsql_stmt *stmt, int index, int value);
/* `nbytes` bytes of UTF-8, or up to the NUL byte when negative. */
QSQL_API int qsql_bind_text(qsql_stmt *stmt, int index, const char *text, int64_t nbytes);
/* `nbytes` bytes; `data` may be NULL when nbytes is 0. */
QSQL_API int qsql_bind_blob(qsql_stmt *stmt, int index, const void *data, size_t nbytes);
/* A vector of `dim` float32 components. */
QSQL_API int qsql_bind_vector(qsql_stmt *stmt, int index, const float *values, size_t dim);
/* The text of a JSON value (`nbytes` bytes, or up to the NUL byte when negative); text that
   is not JSON is QSQL_ERROR. */
QSQL_API int qsql_bind_json(qsql_stmt *stmt, int index, const char *json, int64_t nbytes);
/* Make every parameter unbound again. */
QSQL_API int qsql_clear_bindings(qsql_stmt *stmt);

/* ---- stepping ---- */

/*
 * The first call runs the statement (all of it: the whole result is computed and held by the
 * statement) and returns QSQL_ROW with the first row ready, QSQL_DONE when there is none, or
 * an error. Each later call moves to the next row, reading nothing from the database. After
 * QSQL_DONE or an error, call qsql_reset before stepping again (QSQL_MISUSE otherwise).
 */
QSQL_API int qsql_step(qsql_stmt *stmt);

/* Drop the result and make the statement ready to run again; the bindings stay. QSQL_OK, or
   QSQL_MISUSE for a NULL statement or one that another thread is using. */
QSQL_API int qsql_reset(qsql_stmt *stmt);

/* ---- columns ----
 *
 * Known after the first qsql_step: until then qsql_column_count is 0. Columns are numbered
 * from 0. The getters do not fail: a column out of range, or no current row (before the first
 * step, after QSQL_DONE), reads as NULL: 0, 0.0, or a NULL pointer.
 *
 * Pointers returned point into the statement: valid until the next qsql_step, qsql_reset or
 * qsql_finalize of the statement. Column names are valid until qsql_reset or qsql_finalize.
 */
QSQL_API int qsql_column_count(qsql_stmt *stmt);
QSQL_API const char *qsql_column_name(qsql_stmt *stmt, int col);
/* The type of the value in the current row: QSQL_NULL, QSQL_INTEGER, ... */
QSQL_API int qsql_column_type(qsql_stmt *stmt, int col);
/* An INTEGER; a BOOLEAN as 0 or 1; a REAL cut toward zero (and held within int64_t);
   anything else 0. */
QSQL_API int64_t qsql_column_int64(qsql_stmt *stmt, int col);
/* A REAL; an INTEGER or BOOLEAN converted; anything else 0.0. */
QSQL_API double qsql_column_double(qsql_stmt *stmt, int col);
/* A BOOLEAN as 1 or 0; an INTEGER as whether it is not 0; anything else 0. */
QSQL_API int qsql_column_bool(qsql_stmt *stmt, int col);
/* A TEXT, or the text of a JSON value; NULL for anything else. *nbytes (when not NULL) is the
   length without the closing NUL. */
QSQL_API const char *qsql_column_text(qsql_stmt *stmt, int col, size_t *nbytes);
/* The bytes of a BLOB (or of a TEXT); NULL for anything else, and possibly for an empty BLOB
   (*nbytes says 0). */
QSQL_API const void *qsql_column_blob(qsql_stmt *stmt, int col, size_t *nbytes);
/* The components of a VECTOR, *dim of them; NULL for anything else. */
QSQL_API const float *qsql_column_vector(qsql_stmt *stmt, int col, size_t *dim);
/* Any value as JSON text: NULL as null, a vector as an array of numbers, a BLOB as
   {"$blob": "<base64>"}, a TEXT as a JSON string, a JSON value as itself. */
QSQL_API const char *qsql_column_json(qsql_stmt *stmt, int col, size_t *nbytes);

/*
 * The rows the statement's last run changed (0 when it changes none) and the row id of the
 * last row it added (0 when it added none), known from its first qsql_step until it runs
 * again. Unlike qsql_changes, these belong to the statement: a binding that steps it on
 * another thread reads them there safely.
 */
QSQL_API int64_t qsql_stmt_changes(qsql_stmt *stmt);
QSQL_API int64_t qsql_stmt_last_insert_rowid(qsql_stmt *stmt);

/*
 * How the statement's `retrieve()` was answered, as a JSON object: "strategy", "plan",
 * "eligible", "estimated_recall", and "fallback" when a query by text was answered from the
 * text alone because its model failed. NULL when the statement has run no retrieve(). Valid
 * until qsql_reset or qsql_finalize.
 */
QSQL_API const char *qsql_stmt_info(qsql_stmt *stmt);

/* ---- embedding models ---- */

/* How an HTTP embedding endpoint is called. Fill with qsql_http_options_init. */
typedef struct qsql_http_options {
    size_t size;                      /* sizeof(qsql_http_options) */
    const char *model;                /* the model name sent to the endpoint; NULL: the name registered */
    const char *api_key;              /* sent as `Authorization: Bearer <key>`; NULL: none */
    const char *const *header_names;  /* further request headers, header_count of each */
    const char *const *header_values;
    size_t header_count;
    const char *ca;                   /* whose certificates an https endpoint is believed on: NULL or
                                         "system" (what the operating system trusts), "bundled" (the
                                         list compiled in), or the path of a PEM file */
    double timeout;                   /* seconds for one call; 0 for the default, 120 */
    double query_timeout;             /* seconds for the call that embeds a query's text; 0 for the
                                         default, 10 (or timeout if that is shorter) */
} qsql_http_options;

QSQL_API void qsql_http_options_init(qsql_http_options *options);

/*
 * Make an endpoint that answers like the OpenAI embeddings API (Ollama, llama.cpp,
 * text-embeddings-inference, vLLM, a hosted service) the model `name` of `dim` dimensions:
 * retrieval indexes declared `EMBED WITH 'name'` embed their rows and their queries' texts
 * with it. The engine calls it itself, from the thread that commits or from its own thread.
 * Registered for the open database, so for every handle to it, until the file is closed.
 * `options` may be NULL.
 */
QSQL_API int qsql_register_http_embedder(qsql *db, const char *name, int dim, const char *url, const qsql_http_options *options);

/* ---- functions given to SQL ---- */

typedef struct qsql_context qsql_context;
typedef struct qsql_value qsql_value;
/* Called for each call in SQL with its arguments; it sets its result with one qsql_result_*
   (none: NULL). The arguments and their texts are valid until it returns. */
typedef void (*qsql_function)(qsql_context *ctx, int argc, qsql_value **argv);
typedef void (*qsql_destroy)(void *user_data);

/*
 * Give SQL a function: `name(...)` with `nargs` arguments (-1: any number) calls `function`
 * from now on, in place of a built-in function of that name. A NULL `function` takes it back.
 *
 * The function belongs to the open database, like a model: every handle to it calls it, on
 * the thread that runs the statement, and it must be safe to call from any thread that uses
 * one. `destroy` (may be NULL) is called with `user_data` once the function is replaced, taken
 * back, the database closed, or this call fails; on the thread that does that.
 */
QSQL_API int qsql_create_function(qsql *db, const char *name, int nargs, qsql_function function, void *user_data, qsql_destroy destroy);
/* The user_data the function was given with. */
QSQL_API void *qsql_user_data(qsql_context *ctx);

/* An argument, read as a column is (qsql_column_type and the others). */
QSQL_API int qsql_value_type(qsql_value *value);
QSQL_API int64_t qsql_value_int64(qsql_value *value);
QSQL_API double qsql_value_double(qsql_value *value);
QSQL_API int qsql_value_bool(qsql_value *value);
QSQL_API const char *qsql_value_text(qsql_value *value, size_t *nbytes);
QSQL_API const void *qsql_value_blob(qsql_value *value, size_t *nbytes);
QSQL_API const float *qsql_value_vector(qsql_value *value, size_t *dim);
QSQL_API const char *qsql_value_json(qsql_value *value, size_t *nbytes);

/* The result; every value is copied. Texts with `nbytes` negative end at their NUL byte. */
QSQL_API void qsql_result_null(qsql_context *ctx);
QSQL_API void qsql_result_int64(qsql_context *ctx, int64_t value);
QSQL_API void qsql_result_double(qsql_context *ctx, double value);
QSQL_API void qsql_result_bool(qsql_context *ctx, int value);
QSQL_API void qsql_result_text(qsql_context *ctx, const char *text, int64_t nbytes);
QSQL_API void qsql_result_blob(qsql_context *ctx, const void *data, size_t nbytes);
QSQL_API void qsql_result_vector(qsql_context *ctx, const float *values, size_t dim);
QSQL_API void qsql_result_json(qsql_context *ctx, const char *json, int64_t nbytes);
/* The call fails with this message: the statement returns QSQL_ERROR. */
QSQL_API void qsql_result_error(qsql_context *ctx, const char *message, int64_t nbytes);

/* ---- aggregates and collations given to SQL ---- */

/* Called for a group's result (an aggregate's final function), or for the result of a window's
   frame so far (its value function); it sets it as a function does. */
typedef void (*qsql_final)(qsql_context *ctx);

/*
 * Give SQL an aggregate: `name(...)` with `nargs` arguments (-1: any number) calls `step` with
 * the arguments of each row of a group, then `final` once for the group's result, also for a
 * group no row came to. It stands wherever a built-in aggregate does (GROUP BY, HAVING,
 * DISTINCT, ORDER BY and FILTER inside the call), in place of a function or aggregate of that
 * name. With `value` and `inverse` (both or neither) it is a window function too: as the frame
 * moves, `inverse` takes back each row that leaves it, `step` adds each that comes, and `value`
 * gives the result so far; without them it is refused with OVER. A NULL `step` takes it back;
 * `step` without `final`, or one of `value` and `inverse` without the other, is QSQL_MISUSE.
 *
 * A group keeps its own memory, from qsql_aggregate_context. `final` is called for every group
 * the aggregate began, also one a failed statement leaves (its result is not wanted then): it
 * frees what the group holds. Everything else is as for qsql_create_function: threads, errors
 * (qsql_result_error in any of the four), `user_data` and `destroy`.
 */
QSQL_API int qsql_create_aggregate(qsql *db, const char *name, int nargs, qsql_function step, qsql_final final, qsql_final value, qsql_function inverse, void *user_data, qsql_destroy destroy);
/* The memory of the group: `nbytes` bytes set to zero at the first call that asks for them,
   the same bytes at every call after that, until `final` has returned. With `nbytes` 0 it is
   NULL while no call made it (in `final`: no row came). NULL outside an aggregate. Aligned for
   any type. */
QSQL_API void *qsql_aggregate_context(qsql_context *ctx, size_t nbytes);

/* Compares the texts `a` and `b` (UTF-8, not ending with a NUL byte): negative when `a` comes
   first, 0 when they are equal, positive when `b` does. */
typedef int (*qsql_compare)(void *user_data, const char *a, size_t na, const char *b, size_t nb);

/*
 * Give SQL a collation: `... COLLATE name` compares texts by `compare` from now on, also in
 * place of BINARY, NOCASE or RTRIM (a program's NOCASE stands for the one of the columns
 * declared so as well, in queries). A NULL `compare` takes it back. A column or an index cannot
 * be declared with it: the file keeps BINARY and NOCASE only. An index serves no comparison or
 * order under it. Called as a function given to SQL is, and `user_data` and `destroy` likewise.
 * A statement compares each distinct text with a few others to place it, not every pair: an
 * order that contradicts itself gives some order, never a failure.
 */
QSQL_API int qsql_create_collation(qsql *db, const char *name, qsql_compare compare, void *user_data, qsql_destroy destroy);

#ifdef __cplusplus
}
#endif

#endif /* QSQL_H */
