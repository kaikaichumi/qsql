# SQLAlchemy 與 pandas

<!-- needs: python sqlalchemy pandas -->

為 SQLite 寫的 SQLAlchemy 與 pandas 程式可以直接用在 Qsql 上。SQLAlchemy 的 SQLite 方言允許換掉底下的資料庫模組，把 [`qsql.dbapi2`](sqlite3.md) 交給它就可以；pandas 再使用這個 engine。兩個套件都不是 Qsql 的相依套件，要用的時候自己安裝。

## SQLAlchemy

```python
import datetime
import decimal

import sqlalchemy as sa
import qsql.dbapi2

engine = sa.create_engine("sqlite:///shop.qsql", module=qsql.dbapi2)

meta = sa.MetaData()
customers = sa.Table(
    "customers", meta,
    sa.Column("id", sa.Integer, primary_key=True),
    sa.Column("name", sa.String(50), nullable=False, unique=True),
    sa.Column("joined", sa.Date),
)
orders = sa.Table(
    "orders", meta,
    sa.Column("id", sa.Integer, primary_key=True),
    sa.Column("customer_id", sa.ForeignKey("customers.id"), nullable=False),
    sa.Column("amount", sa.Numeric(10, 2)),
    sa.Column("note", sa.Text),
)
meta.create_all(engine)

with engine.begin() as con:
    con.execute(customers.insert(), [
        {"name": "小陳", "joined": datetime.date(2024, 3, 1)},
        {"name": "Amy", "joined": datetime.date(2024, 5, 20)},
    ])
    added = con.execute(orders.insert(), [
        {"customer_id": 1, "amount": decimal.Decimal("1200.50"), "note": "颱風天延後出貨"},
        {"customer_id": 1, "amount": decimal.Decimal("300.00"), "note": "加購防水套"},
        {"customer_id": 2, "amount": decimal.Decimal("89.90"), "note": "一般出貨"},
    ])
    print(added.rowcount)

with engine.connect() as con:
    query = (
        sa.select(customers.c.name, customers.c.joined, sa.func.count(orders.c.id), sa.func.max(orders.c.amount))
        .join(orders, orders.c.customer_id == customers.c.id)
        .group_by(customers.c.id)
        .order_by(customers.c.name)
    )
    for row in con.execute(query):
        print(row)
```

```output
3
('Amy', datetime.date(2024, 5, 20), 1, Decimal('89.90'))
('小陳', datetime.date(2024, 3, 1), 2, Decimal('1200.50'))
```

- 網址寫 `sqlite:///檔名`，是告訴 SQLAlchemy 用 SQLite 的語法產生 SQL；`module=qsql.dbapi2` 讓它實際讀寫 Qsql 的檔案。這個檔案不是 SQLite 的格式，現有的 SQLite 檔案要先[匯入](sqlite.md)。
- 只在記憶體裡的資料庫寫 `sa.create_engine("sqlite://", module=qsql.dbapi2)`。
- 型別、`RETURNING`、`ON CONFLICT`（`sqlalchemy.dialects.sqlite.insert`）、savepoint（`begin_nested()`）、反射（`sa.inspect(engine)`、`MetaData.reflect()`）、多個執行緒共用一個 engine，結果都和接 `sqlite3` 時相同。

## ORM

```python
from sqlalchemy import orm


class Base(orm.DeclarativeBase):
    pass


class Note(Base):
    __tablename__ = "notes"
    id: orm.Mapped[int] = orm.mapped_column(primary_key=True)
    dept: orm.Mapped[str]
    body: orm.Mapped[str]


Base.metadata.create_all(engine)
with orm.Session(engine) as session:
    session.add_all([
        Note(dept="人事", body="颱風來襲時，各機關停班停課的標準與通報流程"),
        Note(dept="財務", body="營業稅申報期限，以及申請延期的條件"),
        Note(dept="人事", body="颱風過後的補班補課安排"),
    ])
    session.commit()
    print([note.id for note in session.scalars(sa.select(Note).where(Note.dept == "人事").order_by(Note.id))])
```

```output
[1, 3]
```

## 檢索索引與 `retrieve()`

Qsql 自己的敘述用 `sa.text()` 送出。檢索索引建在 ORM 的資料表上，之後經 ORM 寫入的列，一提交就查得到：

```python
with engine.begin() as con:
    con.execute(sa.text("CREATE RETRIEVAL INDEX notes_ri ON notes (body) FILTER (dept)"))

with orm.Session(engine) as session:
    session.add(Note(dept="人事", body="請假規則：事假、病假與颱風假的差別"))
    session.commit()

with engine.connect() as con:
    found = con.execute(
        sa.text("SELECT id, body, round(score, 2) FROM retrieve(notes_ri, text => :q) WHERE dept = :dept LIMIT 3"),
        {"q": "颱風 停班", "dept": "人事"},
    )
    for row in found:
        print(row)
```

```output
(1, '颱風來襲時，各機關停班停課的標準與通報流程', 4.16)
(3, '颱風過後的補班補課安排', 1.99)
(4, '請假規則：事假、病假與颱風假的差別', 1.1)
```

## 外鍵

`qsql.dbapi2` 和 `sqlite3` 一樣，外鍵的檢查預設關閉。照 SQLAlchemy 對 SQLite 的建議，在每個新連線開啟：

```python
strict = sa.create_engine("sqlite:///shop.qsql", module=qsql.dbapi2)


@sa.event.listens_for(strict, "connect")
def foreign_keys_on(connection, record):
    connection.execute("PRAGMA foreign_keys = ON")


try:
    with strict.begin() as con:
        con.execute(orders.insert(), {"customer_id": 999, "amount": 1})
except sa.exc.IntegrityError as e:
    print(type(e.orig).__name__, e.orig)
```

```output
IntegrityError FOREIGN KEY constraint failed
```

## pandas

把 engine 交給 pandas：

```python
import pandas as pd

frame = pd.DataFrame({
    "city": ["台北", "台中", "高雄"],
    "population": [2.5, 2.8, 2.7],
    "updated": pd.to_datetime(["2026-01-01", "2026-01-02", "2026-01-03"]),
})
print(frame.to_sql("cities", engine, index=False))
print(pd.read_sql_query("SELECT city, population FROM cities WHERE population > 2.6 ORDER BY city", engine).values.tolist())
print(pd.read_sql_table("orders", engine)[["customer_id", "note"]].values.tolist())
print(pd.api.types.is_datetime64_any_dtype(pd.read_sql_table("cities", engine)["updated"]))
```

```output
3
[['台中', 2.8], ['高雄', 2.7]]
[[1, '颱風天延後出貨'], [1, '加購防水套'], [2, '一般出貨']]
True
```

直接把 `qsql.dbapi2.connect(...)` 的連線交給 pandas 也可以，資料相同；但 pandas 會警告它只測試過 `sqlite3` 自己的連線，所以建議交 engine。

```python
engine.dispose()
strict.dispose()
```

## 測試的範圍與已知的不同

`engine/crates/qsql-py/tests/test_sqlalchemy_pandas.py` 把同一支程式分別接上 `sqlite3` 與 `qsql.dbapi2`，逐步比對結果：十五種型別的存取、`INSERT`（含 `RETURNING`）、二十多種查詢寫法（join、子查詢、CTE、視窗函式、`CASE`、集合運算）、`UPDATE`／`DELETE` 與影響的列數、交易與 savepoint、違反限制時的例外、`ON CONFLICT`、反射、ORM（關聯、預先載入、串聯刪除）、六個執行緒共用連線池、隔離等級，以及 pandas 的 `to_sql` 與 `read_sql`。測試時的版本是 SQLAlchemy 2.1.10、pandas 3.1.2、Python 3.12。

已知的不同：

- 語法錯誤的訊息是 Qsql 自己的文字（例外的類別相同，都是 `OperationalError`）。
- 其餘和 `sqlite3` 的差異見[從 sqlite3 換過來](sqlite3.md)與[和 SQLite 不同的地方](sql.md#和-sqlite-不同的地方)：例如把不是數字的文字存進整數欄位是錯誤。
- Alembic 等其他以 SQLAlchemy 為基礎的工具沒有測試過。
