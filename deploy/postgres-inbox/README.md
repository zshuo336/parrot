# PostgreSQL 事务收件箱

本目录提供 T14-02 的数据库部分。在 PostgreSQL 17 的 UTF8 数据库中运行一次 `psql -X -v ON_ERROR_STOP=1 -f 001_inbox.sql`。迁移在一个事务中建立表和函数。请使用独立的迁移角色，并保持数据库的 `fsync=on` 与事务的 `synchronous_commit=on`。

迁移角色为实际的接收节点和 actor 路径创建邮箱，记录数据库返回的邮箱 ID 和代次：

```sql
INSERT INTO parrot_inbox.mailbox (receiver, path)
VALUES (convert_to('warehouse.test', 'UTF8'), convert_to('/orders', 'UTF8'))
RETURNING id, epoch;
```

应用为自己的业务定义一个数据库函数。函数使用已认证信封中的目的、来源、会话及序号调用 `parrot_inbox.admit(mailbox_id, epoch, receiver, path, source, session, sequence)`。返回 true 时在同一事务中执行实际业务写入，返回 false 时业务已经提交。任一错误使事务回滚。数据库确认 COMMIT 后，接收端才可发送完成回执。提交结果未知时，使用原身份和序号重投。序号支持 1 至 18446744073709551615。

将 `parrot_inbox` 的 schema USAGE、`admit` 的 EXECUTE 和必需的业务表权限授予受信业务函数的所有者。运行账号只获准执行相应的业务函数。函数应固定 `search_path`，显式限定表名，使用部署绑定的邮箱，并撤销默认的 PUBLIC EXECUTE。对不同信任域分别划定业务函数及其执行权限。[可执行的计数器和权限用例](../../scripts/tests/postgres_inbox.py)

交接时，管理员在事务中调用 `parrot_inbox.promote(mailbox_id, expected_epoch)`。它等待已接纳的旧代事务退出，随后原子核对旧代并返回新代。提交后再将新代次配置给接班的宿主。旧代重试和目的不匹配均返回 SQLSTATE `55000`；序号跳跃返回 `22023`。业务函数以 PostgreSQL 默认的 READ COMMITTED 隔离级别验证。若使用更高隔离级别，调用方须用完整事务重试序列化失败。

在主仓目录准备 PostgreSQL 17 镜像并运行崩溃恢复验收。已有镜像时可直接执行第二行。

```sh
docker pull postgres:17
python3 -O scripts/tests/postgres_inbox.py
```

测试使用独立的无网络容器和临时数据卷。它观察并发重复和接收者换代期间的实际锁等待，在服务强杀重启后重新查询已提交数据，退出时删除该容器和数据卷。成功报告中，`pre_restart` 和 `post_restart` 均为 `[22, 2, 3]`，依次表示业务计数、邮箱代次和已提交序号。重放同一请求得到 `f`。

## 应用宿主

使用 `cargo build --locked -p parrot-app --features postgres --bin parrot-app` 构建运行器。组件工厂为 `parrot.postgres-inbox`。manifest 指定连接 URL 的环境变量名、已配置的邮箱 ID 和代次。示例从 `WAREHOUSE_DATABASE_URL` 读取业务账号连接信息。支持 PostgreSQL Unix 套接字和校验证书及主机名的 TLS TCP 连接。每个邮箱最多并发四个数据库事务，连接池在组件排空时关闭。[组件 manifest](../../crates/parrot-app/examples/postgres-inbox.app.toml)

业务数据库须提供 `parrot_business.apply_envelope(bigint,bigint,text,text,text,text,numeric,text,bytea) RETURNS boolean`。参数依次为邮箱、代次、接收节点、actor 路径、认证来源、会话、序号、消息类型键和原始载荷。业务函数在同一事务中执行去重和业务写入。返回 true 表示首次处理，false 表示已提交的重复。提交出错、超时或结果未知时，宿主向调用端返回错误，发送端保留 WAL 并可重投。

计入余额的示例需要单独的应用数据库、预建的 `parrot_credit_logic` NOLOGIN 角色及 `parrot_credit_worker` 登录角色。由数据库管理员依次安装迁移及示例函数，按 manifest 配置绑定目标邮箱。消息类型 `example.credit.v1` 的载荷为 1 至 20 位十进制 ASCII 数字。用独立数据库检查 `parrot_business.balance` 可核对余额和业务提交次数。[业务函数与授权](credit-example.sql)

端到端回归需要一份空的测试数据库和上述两个角色。将管理员连接配置到 `PARROT_TEST_PG_ADMIN`，将同一数据库的业务账号连接配置到 `WAREHOUSE_DATABASE_URL`。测试会自行安装两个 SQL 文件，注册测试邮箱，通过真实应用进程发送消息并执行接收者换代。

```sh
cargo test --locked -p parrot-app --features postgres --test cloud_proxy -- --ignored application_inbox::postgres::
```

这组用例还会在业务 SQL、数据库 COMMIT 和回执前后强杀接收进程。数据库锁用于确认被中断事务的实际位置。容量场景用五个独立 mTLS 来源占用四个事务槽，取消一名调用者的确认等待，再核对每个来源的 WAL 确认与数据库水位。重新运行整组用例时使用新的空测试库。
