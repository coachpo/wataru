# 由两个实验入口从源码根目录加载；先检查网络空间，再读取容器的名称映射。
[[ -f /.dockerenv && $(ls /sys/class/net) == lo ]] || {
  echo '需要隔离的 Docker --network none' >&2
  exit 1
}

require_exit_name() {
  [[ $(getent -s files hosts only-at-exit.test | awk '{ print $1 }') == 127.0.0.1 ]] || {
    echo '请在启动容器时指定 --add-host only-at-exit.test:127.0.0.1' >&2
    exit 1
  }
}
