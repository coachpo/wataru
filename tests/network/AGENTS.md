# 网络实验

从仓库根按[容器说明](../../docs/network-e2e.md#复现)准备 `bin/test-network`。仅在独立、初始只有回环接口的 `--network none` 容器内给 TUN、网络损伤和本机桥场景配置所需设备、双栈转发和 `NET_ADMIN`；普通性能对照不需要这些权限。直接运行单个脚本前也要满足相同的隔离前提，并用 `TWINFERRY_CORE`、`TWINFERRY_LAB` 指定同一份源码构建的 `twinferry-core` 和 `twinferry-lab`。
