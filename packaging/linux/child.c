/* 非 Node 组件没有监管 IPC。监管者异常退出时，也要释放 UU 账号和独占连接器。 */
#define _POSIX_C_SOURCE 200809L
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/prctl.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc < 3 || prctl(PR_SET_PDEATHSIG, SIGTERM) < 0) {
        perror("PR_SET_PDEATHSIG");
        return 125;
    }
    /* 父进程可能在 fork 和 prctl 之间退出。 */
    if (getppid() != strtol(argv[1], NULL, 10)) return 125;
    execv(argv[2], &argv[2]);
    perror("execv");
    return 126;
}
