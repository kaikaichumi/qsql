"""SQLAlchemy and pandas over `qsql.dbapi2`, beside the same over `sqlite3`.

    pytest engine/crates/qsql-py/tests/test_sqlalchemy_pandas.py

Both libraries are written for sqlite3: SQLAlchemy takes another module for its SQLite
dialect (`create_engine("sqlite:///file", module=qsql.dbapi2)`), pandas takes such an engine
or a connection. `collect` runs one program with a module, step by step: the types of
SQLAlchemy through a table and back, INSERT with and without RETURNING, the SELECTs of the
expression language, UPDATE and DELETE and their row counts, transactions and savepoints,
violated constraints, ON CONFLICT, reflection, the ORM with relationships, a pool used by
six threads, isolation levels; `to_sql` and `read_sql` of pandas through an engine and
through a connection. Every step has to give with `qsql.dbapi2` what it gives with sqlite3.

Skipped where the two libraries are not installed (they are no dependency of Qsql).
Tried with SQLAlchemy 2.1.10 and pandas 3.1.2 on Python 3.12.
"""

import datetime as dt
import decimal
import enum
import sqlite3
import sys
import threading
import warnings

import pytest

sa = pytest.importorskip("sqlalchemy")
pd = pytest.importorskip("pandas")
np = pytest.importorskip("numpy")

from sqlalchemy import orm  # noqa: E402
from sqlalchemy.dialects import sqlite as sqlite_dialect  # noqa: E402

from qsql import dbapi2  # noqa: E402

pytestmark = pytest.mark.skipif(sys.version_info < (3, 12), reason="qsql.dbapi2 is compared with sqlite3 as Python 3.12 and later have it")

STEPS = [
    "dialect", "create_all", "types_round_trip", "insert_and_keys", "selects", "update_delete", "transactions", "integrity_errors", "upsert",
    "reflection", "orm_work", "threads_and_pool", "memory_and_isolation", "drop_all", "pandas_engine", "pandas_raw_connection",
]  # fmt: skip


def collect(m, base):
    """What every step gives with the module `m`, by the step's name."""
    base = str(base).replace("\\", "/")
    OUT = {}
    N = [0]


    def engine(**kw):
        N[0] += 1
        return sa.create_engine(f"sqlite:///{base}/f{N[0]}.db", module=m, **kw)


    def plain(v):
        if isinstance(v, (list, tuple)):
            return [plain(x) for x in v]
        if isinstance(v, dict):
            return {str(k): plain(x) for k, x in sorted(v.items(), key=lambda kv: str(kv[0]))}
        if isinstance(v, float):
            return "nan" if v != v else round(v, 9)
        if isinstance(v, (int, str, bool)) or v is None:
            return v
        if isinstance(v, (np.integer,)):
            return int(v)
        if isinstance(v, (np.floating,)):
            return plain(float(v))
        if isinstance(v, bytes):
            return "bytes:" + v.hex()
        return type(v).__name__ + ":" + str(v)


    def step(f):
        name = f.__name__
        try:
            with warnings.catch_warnings():
                # pandas says of a connection that is not sqlite3's own that it has not tested
                # such, and a datetime goes through the adapter sqlite3 has deprecated
                warnings.simplefilter("ignore")
                OUT[name] = {"got": plain(f())}
        except Exception as e:
            orig = getattr(e, "orig", None)
            OUT[name] = {"error": type(e).__name__, "orig": (type(orig).__name__ + ": " + str(orig)) if orig is not None else str(e)[:300]}
        return f


    class Color(enum.Enum):
        red = 1
        blue = 2


    md = sa.MetaData()
    typed = sa.Table(
        "typed", md,
        sa.Column("id", sa.Integer, primary_key=True),
        sa.Column("s", sa.String(30)), sa.Column("t", sa.Text), sa.Column("f", sa.Float), sa.Column("n", sa.Numeric(10, 2)),
        sa.Column("b", sa.Boolean), sa.Column("ts", sa.DateTime), sa.Column("d", sa.Date), sa.Column("tm", sa.Time),
        sa.Column("blob", sa.LargeBinary), sa.Column("j", sa.JSON), sa.Column("e", sa.Enum(Color)), sa.Column("big", sa.BigInteger),
        sa.Column("u", sa.Uuid), sa.Column("iv", sa.Interval),
    )
    users = sa.Table("users", md, sa.Column("id", sa.Integer, primary_key=True), sa.Column("name", sa.String(50), nullable=False, unique=True), sa.Column("age", sa.Integer, sa.CheckConstraint("age >= 0", name="age_ok")), sa.Column("city", sa.String(20), index=True))
    orders = sa.Table("orders", md, sa.Column("id", sa.Integer, primary_key=True), sa.Column("user_id", sa.ForeignKey("users.id", ondelete="CASCADE"), nullable=False), sa.Column("amount", sa.Float, server_default=sa.text("0")), sa.Column("note", sa.String), sa.Index("orders_user_amount", "user_id", "amount"))

    E = engine()


    @sa.event.listens_for(E, "connect")
    def _fk(dbapi_con, _):
        c = dbapi_con.cursor()
        c.execute("PRAGMA foreign_keys=ON")
        c.close()


    @step
    def dialect():
        with E.connect() as c:
            d = E.dialect
            return [d.name, d.driver, d.insert_returning, d.update_returning, d.delete_returning, d.supports_multivalues_insert, c.exec_driver_sql("SELECT 1").scalar()]


    @step
    def create_all():
        md.create_all(E)
        return sorted(sa.inspect(E).get_table_names())


    @step
    def types_round_trip():
        import uuid
        row = dict(id=1, s="文字", t="long " * 50, f=1.5, n=decimal.Decimal("12.34"), b=True, ts=dt.datetime(2026, 12, 21, 8, 30, 15, 123456), d=dt.date(2026, 1, 2), tm=dt.time(23, 59, 1),
                   blob=b"\x00\x01\xff", j={"a": [1, 2, {"b": None}], "c": "值"}, e=Color.blue, big=2**62, u=uuid.UUID("12345678-1234-5678-1234-567812345678"), iv=dt.timedelta(days=2, seconds=5))
        with E.begin() as c:
            c.execute(typed.insert(), row)
            c.execute(typed.insert(), dict(id=2))
        with E.connect() as c:
            return [list(r) for r in c.execute(sa.select(typed).order_by(typed.c.id))]


    @step
    def insert_and_keys():
        with E.begin() as c:
            r1 = c.execute(users.insert().values(name="amy", age=30, city="台北"))
            r2 = c.execute(users.insert(), [dict(name="bob", age=25, city="台中"), dict(name="carol", age=41, city="台北"), dict(name="dave", age=None, city=None)])
            r3 = c.execute(users.insert().returning(users.c.id, users.c.name), [dict(name="erin", age=19, city="高雄"), dict(name="frank", age=52, city="台北")])
            back = sorted(tuple(x) for x in r3)
            r4 = c.execute(orders.insert().returning(orders.c.id, orders.c.amount), [dict(user_id=1 + i % 6, note=f"n{i}", **({"amount": i * 2.5} if i % 4 else {})) for i in range(40)])
            return [list(r1.inserted_primary_key), r2.rowcount, back, len(r4.all())]


    @step
    def selects():
        out = []
        with E.connect() as c:
            u, o = users, orders
            out.append(c.execute(sa.select(u.c.name, u.c.age).where(u.c.age > 20).order_by(u.c.age.desc()).limit(3).offset(1)).all())
            out.append(c.execute(sa.select(u.c.city, sa.func.count(), sa.func.avg(u.c.age)).group_by(u.c.city).having(sa.func.count() >= 1).order_by(u.c.city.nulls_first())).all())
            out.append(c.execute(sa.select(u.c.name, sa.func.sum(o.c.amount)).join(o, o.c.user_id == u.c.id).group_by(u.c.id).order_by(u.c.name)).all())
            out.append(c.execute(sa.select(u.c.name, sa.func.count(o.c.id)).outerjoin(o, sa.and_(o.c.user_id == u.c.id, o.c.amount > 80)).group_by(u.c.id).order_by(u.c.id)).all())
            sub = sa.select(o.c.user_id, sa.func.max(o.c.amount).label("top")).group_by(o.c.user_id).subquery()
            out.append(c.execute(sa.select(u.c.name, sub.c.top).join(sub, sub.c.user_id == u.c.id).order_by(sub.c.top.desc(), u.c.name)).all())
            cte = sa.select(o.c.user_id, sa.func.count().label("n")).group_by(o.c.user_id).cte("per_user")
            out.append(c.execute(sa.select(cte.c.user_id, cte.c.n).where(cte.c.n > 5).order_by(cte.c.user_id)).all())
            out.append(c.execute(sa.select(o.c.id, sa.func.row_number().over(partition_by=o.c.user_id, order_by=o.c.amount.desc()), sa.func.sum(o.c.amount).over(order_by=o.c.id)).where(o.c.id <= 8).order_by(o.c.id)).all())
            out.append(c.execute(sa.select(u.c.name, sa.case((u.c.age < 30, "young"), (u.c.age >= 30, "older"), else_="?")).order_by(u.c.id)).all())
            out.append(c.execute(sa.union(sa.select(u.c.city).where(u.c.age > 40), sa.select(u.c.city).where(u.c.age < 20)).order_by("city")).all())
            out.append(c.execute(sa.select(u.c.name).where(sa.exists().where(o.c.user_id == u.c.id).where(o.c.amount > 90)).order_by(u.c.name)).all())
            out.append(c.execute(sa.select(u.c.name).where(u.c.id.in_([1, 3, 5, 99])).order_by(u.c.name)).all())
            out.append(c.execute(sa.select(u.c.name).where(u.c.name.like("%a%")).where(u.c.age.between(20, 45)).order_by(u.c.name)).all())
            out.append(c.execute(sa.select(u.c.name).where(u.c.name.ilike("A%") | u.c.city.is_(None)).order_by(u.c.name)).all())
            out.append(c.execute(sa.select(sa.distinct(u.c.city)).order_by(u.c.city)).all())
            out.append(c.execute(sa.select(sa.cast(u.c.age, sa.String), sa.func.coalesce(u.c.city, "無"), u.c.name + "!", sa.func.length(u.c.name), sa.func.upper(u.c.name)).order_by(u.c.id)).all())
            out.append(c.execute(sa.select(u.c.name.concat("-").concat(u.c.city), u.c.age % 7, u.c.age / 4, u.c.age // 4).where(u.c.age.is_not(None)).order_by(u.c.id)).all())
            out.append(c.execute(sa.text("SELECT name FROM users WHERE age > :a AND city = :c ORDER BY name"), {"a": 20, "c": "台北"}).all())
            out.append(c.exec_driver_sql("SELECT count(*), max(amount) FROM orders WHERE user_id = ?", (2,)).all())
            out.append(c.execute(sa.select(sa.func.strftime("%Y-%m", sa.literal("2026-12-21")), sa.func.date("2026-12-21", "+1 month"), sa.func.round(sa.literal(2.567), 1), sa.func.abs(-3), sa.literal(7) / 2, sa.func.group_concat(sa.literal("x")))).all())
            r = c.execute(sa.select(u).order_by(u.c.id).limit(2))
            out.append([list(r.keys()), [dict(x._mapping) for x in r]])
            out.append(c.execute(sa.select(sa.func.count()).select_from(o)).scalar_one())
        return out


    @step
    def update_delete():
        with E.begin() as c:
            a = c.execute(users.update().where(users.c.city == "台北").values(age=users.c.age + 1)).rowcount
            b = c.execute(users.update().where(users.c.name == "bob").values(city="新竹").returning(users.c.id, users.c.city)).all()
            d = c.execute(orders.delete().where(orders.c.amount > 90)).rowcount
            e = c.execute(orders.delete().where(orders.c.id == 1).returning(orders.c.id, orders.c.note)).all()
            f = c.execute(users.update(), [{"id": 1, "age": 99}]).rowcount if False else c.execute(users.update().where(users.c.id == sa.bindparam("i")).values(age=sa.bindparam("a")), [{"i": 1, "a": 61}, {"i": 2, "a": 62}]).rowcount
            return [a, b, d, e, f, c.execute(sa.select(users.c.name, users.c.age).order_by(users.c.id)).all()]


    @step
    def transactions():
        out = []
        with E.connect() as c:
            t = c.begin()
            c.execute(users.insert().values(name="temp", age=1))
            t.rollback()
            out.append(c.execute(sa.select(sa.func.count()).select_from(users).where(users.c.name == "temp")).scalar())
        try:
            with E.begin() as c:
                c.execute(users.insert().values(name="temp2", age=1))
                raise RuntimeError("stop")
        except RuntimeError:
            pass
        with E.begin() as c:
            c.execute(users.insert().values(name="kept", age=5))
            sp = c.begin_nested()
            c.execute(users.insert().values(name="in savepoint", age=6))
            sp.rollback()
            with c.begin_nested():
                c.execute(users.insert().values(name="in savepoint 2", age=7))
        with E.connect() as c:
            out.append(c.execute(sa.select(users.c.name).where(users.c.age < 10).order_by(users.c.name)).all())
        return out


    @step
    def integrity_errors():
        out = []
        for stmt in [users.insert().values(name="amy", age=1), users.insert().values(name=None), users.insert().values(name="neg", age=-1), orders.insert().values(user_id=9999, amount=1), users.insert().values(id=1, name="again")]:
            try:
                with E.begin() as c:
                    c.execute(stmt)
                out.append("no error")
            except sa.exc.IntegrityError as e:
                out.append(["IntegrityError", type(e.orig).__name__, str(e.orig), getattr(e.orig, "sqlite_errorname", None)])
            except Exception as e:
                out.append([type(e).__name__, str(getattr(e, "orig", e))[:200]])
        for text in ["SELECT nope FROM users", "SELEC 1", "SELECT * FROM missing"]:
            try:
                with E.connect() as c:
                    c.execute(sa.text(text))
                out.append("no error")
            except Exception as e:
                # (a syntax error has Qsql's own words: the class is what a program catches)
                words = "" if text.startswith("SELEC ") else str(getattr(e, "orig", e))[:200]
                out.append([type(e).__name__, type(getattr(e, "orig", e)).__name__, words])
        with E.begin() as c:
            n = c.execute(users.delete().where(users.c.name == "carol")).rowcount
            out.append([n, c.execute(sa.select(sa.func.count()).select_from(orders).where(orders.c.user_id == 3)).scalar()])
        return out


    @step
    def upsert():
        ins = sqlite_dialect.insert(users)
        with E.begin() as c:
            c.execute(ins.values(name="amy", age=1, city="x").on_conflict_do_nothing(index_elements=["name"]))
            s = ins.values(name="bob", age=70, city="y")
            c.execute(s.on_conflict_do_update(index_elements=[users.c.name], set_={"age": s.excluded.age, "city": users.c.city + "+" + s.excluded.city}))
            s = ins.values([dict(name="zed", age=1, city="a"), dict(name="amy", age=2, city="b")])
            c.execute(s.on_conflict_do_update(index_elements=["name"], set_={"age": s.excluded.age}, where=users.c.age > 0))
            return c.execute(sa.select(users.c.name, users.c.age, users.c.city).where(users.c.name.in_(["amy", "bob", "zed"])).order_by(users.c.name)).all()


    @step
    def reflection():
        with E.begin() as c:
            c.execute(sa.text("CREATE VIEW big_orders AS SELECT id, user_id, amount FROM orders WHERE amount > 50"))
            c.execute(sa.text("CREATE TABLE plain (a INTEGER NOT NULL DEFAULT 5, b VARCHAR(10) DEFAULT 'x', c NUMERIC(8,3), d DATETIME, e BLOB, f REAL, g BOOLEAN, PRIMARY KEY (a, b), UNIQUE (c, d), CHECK (f > 0))"))
        i = sa.inspect(E)
        out = {"tables": sorted(i.get_table_names()), "views": i.get_view_names(), "view": " ".join(i.get_view_definition("big_orders").split())}
        for t in ["users", "orders", "plain", "typed"]:
            out[t] = {
                "columns": [[c["name"], str(c["type"]), c["nullable"], str(c["default"]), c["primary_key"]] for c in i.get_columns(t)],
                "pk": i.get_pk_constraint(t)["constrained_columns"],
                "fks": [[f["constrained_columns"], f["referred_table"], f["referred_columns"], f.get("options")] for f in i.get_foreign_keys(t)],
                "indexes": sorted([x["name"], x["column_names"], bool(x["unique"])] for x in i.get_indexes(t)),
                "unique": sorted(u["column_names"] for u in i.get_unique_constraints(t)),
                "checks": sorted(" ".join(ch["sqltext"].split()) for ch in i.get_check_constraints(t)),
            }
        out["has"] = [i.has_table("users"), i.has_table("nope"), i.has_index("orders", "orders_user_amount")]
        m2 = sa.MetaData()
        m2.reflect(E)
        out["reflected"] = {n: [c.name for c in t.columns] for n, t in sorted(m2.tables.items())}
        t = sa.Table("plain", sa.MetaData(), autoload_with=E)
        with E.begin() as c:
            c.execute(t.insert().values(b="k", c=decimal.Decimal("1.5"), f=2.0, g=True, d=dt.datetime(2026, 1, 1)))
            out["autoload rows"] = c.execute(sa.select(t)).all()
        return out


    class Base(orm.DeclarativeBase):
        pass


    class Author(Base):
        __tablename__ = "author"
        id: orm.Mapped[int] = orm.mapped_column(primary_key=True)
        name: orm.Mapped[str] = orm.mapped_column(sa.String(40), unique=True)
        born: orm.Mapped[dt.date | None]
        books: orm.Mapped[list["Book"]] = orm.relationship(back_populates="author", cascade="all, delete-orphan", order_by="Book.id")


    class Book(Base):
        __tablename__ = "book"
        id: orm.Mapped[int] = orm.mapped_column(primary_key=True)
        title: orm.Mapped[str]
        pages: orm.Mapped[int] = orm.mapped_column(default=100)
        price: orm.Mapped[decimal.Decimal | None] = orm.mapped_column(sa.Numeric(8, 2))
        author_id: orm.Mapped[int] = orm.mapped_column(sa.ForeignKey("author.id"))
        author: orm.Mapped[Author] = orm.relationship(back_populates="books")
        tags: orm.Mapped[dict | None] = orm.mapped_column(sa.JSON)


    @step
    def orm_work():
        out = []
        Base.metadata.create_all(E)
        with orm.Session(E) as s:
            a = Author(name="金庸", born=dt.date(1924, 3, 10), books=[Book(title="射鵰英雄傳", pages=1200, price=decimal.Decimal("450.00"), tags={"genre": "武俠", "n": 1}), Book(title="笑傲江湖", price=decimal.Decimal("399.50"))])
            b = Author(name="Tolkien", books=[Book(title="The Hobbit", pages=310, tags={"genre": "fantasy", "n": 2})])
            s.add_all([a, b])
            s.flush()
            out.append([a.id, b.id, [k.id for k in a.books], a.books[1].pages])
            s.add_all([Author(name=f"a{i}") for i in range(30)])
            s.commit()
            out.append(s.scalar(sa.select(sa.func.count()).select_from(Author)))
        with orm.Session(E) as s:
            out.append([(x.name, [k.title for k in x.books]) for x in s.scalars(sa.select(Author).options(orm.selectinload(Author.books)).where(Author.id <= 2).order_by(Author.id))])
            out.append([(k.title, k.author.name) for k in s.scalars(sa.select(Book).options(orm.joinedload(Book.author)).order_by(Book.title))])
            out.append(s.execute(sa.select(Author.name, sa.func.count(Book.id), sa.func.sum(Book.price)).join(Author.books).group_by(Author.id).order_by(Author.name)).all())
            out.append(s.scalars(sa.select(Book.title).where(Book.tags["genre"].as_string() == "武俠")).all())
            out.append(s.scalars(sa.select(Book.title).where(Book.tags["n"].as_integer() >= 2)).all())
            g = s.get(Author, 1)
            g.name = "金庸（查良鏞）"
            g.books.append(Book(title="天龍八部", pages=2000))
            del g.books[0]
            s.commit()
            out.append([g.name, [k.title for k in g.books], s.scalar(sa.select(sa.func.count()).select_from(Book))])
            s.delete(s.get(Author, 2))
            s.commit()
            out.append(s.scalars(sa.select(Book.title).order_by(Book.id)).all())
            try:
                s.add(Author(name="a1"))
                s.commit()
            except sa.exc.IntegrityError as e:
                s.rollback()
                out.append(["IntegrityError", str(e.orig)])
            out.append(s.execute(sa.update(Book).where(Book.pages > 1000).values(pages=Book.pages + 1)).rowcount)
            out.append(s.execute(sa.delete(Author).where(Author.name.like("a2%"))).rowcount)
            s.commit()
            out.append(s.scalars(sa.insert(Author).returning(Author.id), [{"name": f"bulk{i}"} for i in range(5)]).all())
            s.commit()
            out.append(s.scalar(sa.select(sa.func.count()).select_from(Author)))
        return out


    @step
    def threads_and_pool():
        e = engine()
        t = sa.Table("c", sa.MetaData(), sa.Column("id", sa.Integer, primary_key=True), sa.Column("who", sa.Integer))
        t.metadata.create_all(e)
        errs = []

        def work(k):
            try:
                for i in range(25):
                    with e.begin() as c:
                        c.execute(t.insert().values(who=k))
                    with e.connect() as c:
                        c.execute(sa.select(sa.func.count()).select_from(t)).scalar()
            except Exception as x:
                errs.append(type(x).__name__ + ": " + str(x)[:150])

        ts = [threading.Thread(target=work, args=(k,)) for k in range(6)]
        [x.start() for x in ts]
        [x.join() for x in ts]
        with e.connect() as c:
            got = c.execute(sa.select(t.c.who, sa.func.count()).group_by(t.c.who).order_by(t.c.who)).all()
        e.dispose()
        return [type(e.pool).__name__, errs, got]


    @step
    def memory_and_isolation():
        out = []
        e = sa.create_engine("sqlite://", module=m)
        with e.begin() as c:
            c.execute(sa.text("CREATE TABLE t (a INTEGER)"))
            c.execute(sa.text("INSERT INTO t VALUES (1), (2)"))
        with e.connect() as c:
            out.append([type(e.pool).__name__, c.execute(sa.text("SELECT sum(a) FROM t")).scalar()])
        e.dispose()
        e = engine(isolation_level="AUTOCOMMIT")
        with e.connect() as c:
            c.execute(sa.text("CREATE TABLE t (a INTEGER)"))
            c.execute(sa.text("INSERT INTO t VALUES (1)"))
        with e.connect() as c:
            out.append(c.execute(sa.text("SELECT count(*) FROM t")).scalar())
        e.dispose()
        e = engine()
        with e.connect().execution_options(isolation_level="SERIALIZABLE") as c:
            out.append([c.get_isolation_level(), c.execute(sa.text("SELECT 1")).scalar()])
        with e.connect() as c:
            out.append(c.get_isolation_level())
        e.dispose()
        return out


    @step
    def drop_all():
        with E.begin() as c:
            c.execute(sa.text("DROP VIEW big_orders"))
            c.execute(sa.text("CREATE INDEX users_age ON users (age)"))
            c.execute(sa.text("ALTER TABLE users ADD COLUMN email VARCHAR(50)"))
            c.execute(sa.text("ALTER TABLE users RENAME COLUMN city TO town"))
        cols = [c["name"] for c in sa.inspect(E).get_columns("users")]
        md.drop_all(E)
        Base.metadata.drop_all(E)
        return [cols, sorted(sa.inspect(E).get_table_names())]


    # ---- pandas
    frame = pd.DataFrame({
        "i": [1, 2, 3, 4],
        "f": [1.5, float("nan"), -2.25, 1e10],
        "s": ["甲", None, "c", "d'quote"],
        "b": [True, False, True, False],
        "ts": pd.to_datetime(["2026-01-01 10:00:00", "2026-02-03 04:05:06", None, "2026-12-31 23:59:59"]),
        "cat": pd.Categorical(["x", "y", "x", "z"]),
    })


    def rows(df):
        return [list(df.columns), [str(t) for t in df.dtypes], [[plain(v.item() if hasattr(v, "item") else v) if not (isinstance(v, float) and v != v) and v is not pd.NaT and v is not None and not (hasattr(pd, "isna") and pd.api.types.is_scalar(v) and pd.isna(v)) else None for v in r] for r in df.itertuples(index=False, name=None)]]


    @step
    def pandas_engine():
        e = engine()
        out = []
        out.append(frame.to_sql("frame", e, index=False))
        out.append(rows(pd.read_sql_query("SELECT * FROM frame ORDER BY i", e)))
        out.append(rows(pd.read_sql_table("frame", e, parse_dates=["ts"])))
        out.append(rows(pd.read_sql_query(sa.text("SELECT i, s FROM frame WHERE i > :n ORDER BY i"), e, params={"n": 2})))
        out.append(rows(pd.read_sql("SELECT i, ts FROM frame ORDER BY i", e, parse_dates={"ts": "%Y-%m-%d %H:%M:%S.%f"}, index_col="i").reset_index()))
        out.append(frame.to_sql("frame", e, index=False, if_exists="append", method="multi", chunksize=2))
        out.append(pd.read_sql_query("SELECT count(*) AS n, sum(i) AS t FROM frame", e).values.tolist())
        out.append(frame.set_index("i").to_sql("frame", e, if_exists="replace", index=True, index_label="key", dtype={"f": sa.Numeric(12, 3), "s": sa.String(20)}))
        insp = sa.inspect(e)
        out.append([[c["name"], str(c["type"])] for c in insp.get_columns("frame")])
        out.append(sorted([x["name"], x["column_names"]] for x in insp.get_indexes("frame")))
        try:
            frame.to_sql("frame", e, index=False, if_exists="fail")
            out.append("no error")
        except ValueError as x:
            out.append("ValueError: " + str(x))
        big = pd.DataFrame({"k": np.arange(20000), "v": np.arange(20000) * 0.5, "w": [f"w{i % 50}" for i in range(20000)]})
        out.append(big.to_sql("big", e, index=False, chunksize=5000))
        out.append([len(c) for c in pd.read_sql_query("SELECT * FROM big ORDER BY k", e, chunksize=7000)])
        out.append(pd.read_sql_query("SELECT w, count(*) AS n, avg(v) AS m FROM big GROUP BY w ORDER BY n DESC, w LIMIT 3", e).values.tolist())
        out.append(rows(pd.read_sql_query("SELECT k, v FROM big WHERE k < 3", e, dtype={"v": "float32"})))
        e.dispose()
        return out


    @step
    def pandas_raw_connection():
        con = m.connect(f"{base}/raw.db")
        out = []
        out.append(frame.drop(columns=["cat"]).to_sql("frame", con, index=False))
        out.append(rows(pd.read_sql_query("SELECT * FROM frame ORDER BY i", con)))
        out.append(rows(pd.read_sql("SELECT i, s FROM frame WHERE i >= ? ORDER BY i", con, params=(3,))))
        out.append(frame[["i", "s"]].to_sql("frame", con, index=True, if_exists="replace"))
        out.append(rows(pd.read_sql_query("SELECT * FROM frame ORDER BY i", con, index_col=None)))
        out.append(frame[["i", "f"]].to_sql("frame", con, index=False, if_exists="append") if False else frame[["i", "s"]].to_sql("frame", con, index=True, if_exists="append"))
        out.append(pd.read_sql_query("SELECT count(*) AS n FROM frame", con).values.tolist())
        con.close()
        return out

    E.dispose()
    return OUT


@pytest.fixture(scope="module")
def outcomes(tmp_path_factory):
    return collect(sqlite3, tmp_path_factory.mktemp("sqlite3")), collect(dbapi2, tmp_path_factory.mktemp("qsql"))


def test_every_step_is_there(outcomes):
    theirs, mine = outcomes
    assert list(theirs) == STEPS and list(mine) == STEPS


@pytest.mark.parametrize("step", STEPS)
def test_as_with_sqlite3(outcomes, step):
    theirs, mine = outcomes
    assert "error" not in theirs[step], theirs[step]
    assert mine[step] == theirs[step]


def test_an_insert_says_how_many_rows(outcomes):
    """What was -1 until the cursor kept its `rowcount` when closed."""
    mine = outcomes[1]
    assert mine["insert_and_keys"]["got"][1] == 3
    assert [mine["pandas_engine"]["got"][i] for i in (0, 5, 7, 11)] == [4, 4, 4, 20000]
