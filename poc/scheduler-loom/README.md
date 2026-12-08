# Thread 邮箱调度交接

在项目根目录运行 `cargo test --locked --release --manifest-path poc/scheduler-loom/Cargo.toml --test ownership`。六个测试直接编译 Thread 邮箱的 schedule_state.rs，使用 Loom 的原子类型探索生产者和工作线程的交错执行。

模型从空槽、已占用槽或已有待处理唤醒开始，检查新入队与保留执行权的互斥、两个生产者的唤醒合并、消息发布的可见性、注册交接，以及终止释放后新任务能否获得槽。模型的外部观测是调用返回值、待交付消息和下一次入队结果。实际队列、工作线程及分片注册的集成回归位于 parrot 包。
