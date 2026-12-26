#define _GNU_SOURCE
#include <arpa/inet.h>
#include <err.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/capability.h>
#include <linux/if_tun.h>
#include <linux/rtnetlink.h>
#include <net/if.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <unistd.h>

#define DEVICE "wataru0"
#define MIN_MTU 1280
#define MAX_MTU 9000

static struct in_addr peer4;
static struct in6_addr peer6;

static void check_forwarding(const char *file) {
    char value;
    int fd = open(file, O_RDONLY | O_CLOEXEC);
    if (fd < 0 || read(fd, &value, 1) != 1) err(1, "%s", file);
    close(fd);
    if (value != '1') errx(1, "forwarding disabled: %s", file);
}

// 点对点、独占的地址不需要邻居探测；必须在报告就绪之前可用，不能等待 IPv6 DAD。
static void add_address(unsigned index, int family, const char *address, unsigned prefix) {
    struct {
        struct nlmsghdr header;
        struct ifaddrmsg addr;
        struct rtattr local;
        uint8_t bytes[16];
    } msg = {
        .header = {
            .nlmsg_type = RTM_NEWADDR,
            .nlmsg_flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_EXCL | NLM_F_ACK,
            .nlmsg_seq = 1,
        },
        .addr = {
            .ifa_family = family,
            .ifa_prefixlen = prefix,
            .ifa_flags = family == AF_INET6 ? IFA_F_NODAD : 0,
            .ifa_index = index,
        },
        .local = {
            .rta_len = RTA_LENGTH(family == AF_INET6 ? 16 : 4),
            .rta_type = IFA_LOCAL,
        },
    };
    msg.header.nlmsg_len = NLMSG_LENGTH(sizeof(msg.addr)) + msg.local.rta_len;
    if (inet_pton(family, address, msg.bytes) != 1) errx(1, "invalid interface address");
    const struct sockaddr_nl kernel = { .nl_family = AF_NETLINK };
    int fd = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    if (fd < 0 || sendto(fd, &msg, msg.header.nlmsg_len, 0,
                         (const struct sockaddr *)&kernel, sizeof(kernel)) < 0)
        err(1, "RTM_NEWADDR %s", address);
    struct {
        struct nlmsghdr header;
        struct nlmsgerr ack;
    } reply;
    ssize_t n = recv(fd, &reply, sizeof(reply), 0);
    if (n < 0) err(1, "netlink");
    if ((size_t)n < sizeof(reply) || reply.header.nlmsg_type != NLMSG_ERROR)
        errx(1, "missing RTM_NEWADDR acknowledgement");
    if (reply.ack.error) {
        errno = -reply.ack.error;
        err(1, "RTM_NEWADDR %s", address);
    }
    close(fd);
}

// 即使指定 NODAD，IPv6 local 路由也可能晚于 RTM_NEWADDR ACK。
// 先订阅再配置，避免就绪后的第一个包被误转发回隧道。
static void add_ipv6(unsigned index) {
    const char *address = "fd77:7761:7461:7275::1";
    struct in6_addr local;
    inet_pton(AF_INET6, address, &local);
    int watch = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    const struct sockaddr_nl groups = { .nl_family = AF_NETLINK, .nl_groups = RTMGRP_IPV6_ROUTE };
    const struct timeval timeout = { .tv_sec = 5 };
    if (watch < 0 || bind(watch, (const struct sockaddr *)&groups, sizeof(groups)) < 0 ||
        setsockopt(watch, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) < 0)
        err(1, "subscribe to IPv6 routes");
    add_address(index, AF_INET6, address, 126);
    for (;;) {
        _Alignas(struct nlmsghdr) uint8_t buf[8192];
        int n = recv(watch, buf, sizeof(buf), 0);
        if (n <= 0) err(1, "waiting for IPv6 local route");
        for (struct nlmsghdr *h = (void *)buf; NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
            if (h->nlmsg_type != RTM_NEWROUTE) continue;
            struct rtmsg *rt = NLMSG_DATA(h);
            if (rt->rtm_type != RTN_LOCAL || rt->rtm_dst_len != 128) continue;
            int len = RTM_PAYLOAD(h);
            bool match = false;
            unsigned oif = 0;
            for (struct rtattr *a = RTM_RTA(rt); RTA_OK(a, len); a = RTA_NEXT(a, len)) {
                if (a->rta_type == RTA_DST && RTA_PAYLOAD(a) == sizeof(local))
                    match = !memcmp(RTA_DATA(a), &local, sizeof(local));
                if (a->rta_type == RTA_OIF && RTA_PAYLOAD(a) == sizeof(oif))
                    memcpy(&oif, RTA_DATA(a), sizeof(oif));
            }
            if (match && oif == index) {
                close(watch);
                return;
            }
        }
    }
}

static int open_device(void) {
    check_forwarding("/proc/sys/net/ipv4/ip_forward");
    check_forwarding("/proc/sys/net/ipv6/conf/all/forwarding");
    int fd = open("/dev/net/tun", O_RDWR | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) err(1, "/dev/net/tun");
    return fd;
}

// 诊断时使用进程实际获得的能力，不假设文件上的 setcap 一定生效，也不注册设备。
static void check_device(void) {
    int fd = open_device();
    unsigned features;
    if (ioctl(fd, TUNGETFEATURES, &features) < 0) err(1, "TUNGETFEATURES");
    close(fd);
    if (!(features & IFF_TUN) || !(features & IFF_NO_PI)) errx(1, "TUN features unavailable");
    struct __user_cap_header_struct hdr = { .version = _LINUX_CAPABILITY_VERSION_3 };
    struct __user_cap_data_struct caps[_LINUX_CAPABILITY_U32S_3];
    if (syscall(SYS_capget, &hdr, caps) < 0) err(1, "capget");
    if (!(caps[CAP_TO_INDEX(CAP_NET_ADMIN)].effective & CAP_TO_MASK(CAP_NET_ADMIN)))
        errx(1, "missing effective CAP_NET_ADMIN");
}

static int open_tun(int mtu) {
    int fd = open_device();
    // 禁止附着到第二个会话或管理员已有设备；最后一个 fd 关闭即删除接口及其路由。
    struct ifreq req = { .ifr_name = DEVICE, .ifr_flags = (short)(IFF_TUN | IFF_NO_PI | IFF_TUN_EXCL) };
    if (ioctl(fd, TUNSETIFF, &req) < 0) err(1, "TUNSETIFF " DEVICE);
    int ctl = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (ctl < 0) err(1, "socket");
    req.ifr_mtu = mtu;
    if (ioctl(ctl, SIOCSIFMTU, &req) < 0) err(1, "SIOCSIFMTU");
    unsigned index = if_nametoindex(DEVICE);
    if (!index) err(1, "if_nametoindex");
    req.ifr_flags = IFF_UP;
    if (ioctl(ctl, SIOCSIFFLAGS, &req) < 0) err(1, "SIOCSIFFLAGS");
    close(ctl);
    add_address(index, AF_INET, "10.77.0.1", 30);
    add_ipv6(index);

    // 转发阶段不保留配置网络的能力。
    struct __user_cap_header_struct hdr = { .version = _LINUX_CAPABILITY_VERSION_3 };
    struct __user_cap_data_struct empty[_LINUX_CAPABILITY_U32S_3] = {0};
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 || syscall(SYS_capset, &hdr, empty) < 0)
        err(1, "drop capabilities");
    return fd;
}

static unsigned be16(const uint8_t *p) {
    return (p[0] << 8) | p[1];
}

// 保留分片及扩展首部，重组和校验由 IP 栈完成；限制本会话的源地址和回包目的地址。
static bool for_peer(const uint8_t *p, size_t n, bool from_peer) {
    if (n >= 20 && p[0] >> 4 == 4) {
        unsigned ihl = (p[0] & 15) * 4;
        return ihl >= 20 && ihl <= n && be16(p + 2) == n &&
               !memcmp(p + (from_peer ? 12 : 16), &peer4, sizeof(peer4));
    }
    return n >= 40 && p[0] >> 4 == 6 && be16(p + 4) == n - 40 &&
           !memcmp(p + (from_peer ? 8 : 24), &peer6, sizeof(peer6));
}

static void nonblock(int fd) {
    int flags = fcntl(fd, F_GETFL);
    if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK) < 0) err(1, "fcntl");
}

static bool retry(void) {
    return errno == EINTR || errno == EAGAIN;
}

// 每个方向最多等待一帧；stdout 阻塞不能阻止另一方向的完整包进入内核。
static void pump(int tun, unsigned mtu) {
    uint8_t in[2 + MAX_MTU], out[2 + MAX_MTU + 1] = {0};
    size_t have = 0, need = 2;
    size_t sent = 0, pending = 2;  // 仅开头的 00 00 表示接口就绪。
    bool reading = true;
    nonblock(STDIN_FILENO);
    nonblock(STDOUT_FILENO);
    while (reading || pending) {
        struct pollfd fds[] = {
            { .fd = reading && have < need ? STDIN_FILENO : -1, .events = POLLIN },
            { .fd = STDOUT_FILENO, .events = pending ? POLLOUT : 0 },
            { .fd = reading ? tun : -1, .events = (pending ? 0 : POLLIN) | (have == need ? POLLOUT : 0) },
        };
        if (poll(fds, 3, -1) < 0) {
            if (errno == EINTR) continue;
            err(1, "poll");
        }
        if ((fds[0].revents & (POLLERR | POLLNVAL)) ||
            ((fds[1].revents | fds[2].revents) & (POLLERR | POLLHUP | POLLNVAL)))
            errx(1, "TUN or control channel closed");

        if (fds[0].revents & (POLLIN | POLLHUP)) {
            ssize_t n = read(STDIN_FILENO, in + have, need - have);
            if (n < 0) {
                if (!retry()) err(1, "read stdin");
            } else if (n == 0) {
                if (have) errx(1, "truncated IP frame");
                // 会话结束后不再取新包，但已经写出的长度前缀必须有完整的包体。
                reading = false;
            } else {
                have += n;
                if (have == 2) {
                    unsigned len = be16(in);
                    if (len < 20 || len > mtu) errx(1, "invalid IP frame length");
                    need = len + 2;
                }
                if (have == need && !for_peer(in + 2, need - 2, true))
                    errx(1, "invalid IP packet or source");
            }
        }
        if (fds[2].revents & POLLOUT) {
            ssize_t n = write(tun, in + 2, need - 2);
            if (n < 0) {
                if (!retry()) err(1, "write TUN");
            } else {
                // TUN 写入是原子数据报，不能把短写的尾巴当作新包写入。
                if ((size_t)n != need - 2) errx(1, "short TUN packet write");
                have = 0;
                need = 2;
            }
        }
        if (reading && (fds[2].revents & POLLIN)) {
            ssize_t n = read(tun, out + 2, mtu + 1);
            if (n < 0) {
                if (!retry()) err(1, "read TUN");
            } else if (n == 0 || (size_t)n > mtu) {
                errx(1, "invalid TUN packet length");
            } else if (for_peer(out + 2, n, false)) {
                out[0] = n >> 8;
                out[1] = n & 255;
                pending = n + 2;
                sent = 0;
            }
        }
        if (fds[1].revents & POLLOUT) {
            ssize_t n = write(STDOUT_FILENO, out + sent, pending);
            if (n < 0) {
                if (!retry()) err(1, "write stdout");
            } else {
                sent += n;
                pending -= n;
            }
        }
    }
}

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "--check")) {
        check_device();
        return 0;
    }
    if (argc != 3 || strcmp(argv[1], "--mtu")) errx(2, "usage: wataru-tun --check | --mtu 1280..9000");
    char *end;
    long mtu = strtol(argv[2], &end, 10);
    if (*end || mtu < MIN_MTU || mtu > MAX_MTU) errx(2, "invalid MTU");
    inet_pton(AF_INET, "10.77.0.2", &peer4);
    inet_pton(AF_INET6, "fd77:7761:7461:7275::2", &peer6);
    int fd = open_tun((int)mtu);
    pump(fd, (unsigned)mtu);
    close(fd);
    return 0;
}
