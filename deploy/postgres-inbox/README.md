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

在本机已有 `postgres:17` 镜像时，从主仓执行：

```sh
python3 scripts/tests/postgres_inbox.py
```

测试使用独立的无网络容器和临时数据卷。它观察并发重复和接收者换代期间的实际锁等待，在服务强杀重启后重新查询已提交数据，退出时删除该容器和数据卷。当前验收覆盖数据库事务和代次围栏。Parrot 宿主通过网络实际投递、发送端接收回执和恢复重连仍由 T14-02 跟踪。
