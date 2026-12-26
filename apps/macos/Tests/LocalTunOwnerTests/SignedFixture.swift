import Darwin
import Foundation
import Testing

/// 一次测试独占的目录，程序在其中按需安装和临时签名。
///
/// 替身代替内核、来源应用和启动它们的宿主。它的第一个参数与内核的角色在同一位置，只供核验读取，行为由
/// 第二个参数决定。标准输入关闭即退出，测试中断时不留下进程。
struct SignedFixture {
    private final class Marker {}

    let root: URL
    /// 未另行签名的替身，文件名不属于 Wataru 的任何组件。
    let program: URL
    /// 本轮构建的核验工具，与测试包在同一个产物目录。
    static let ownerTool = Bundle(for: Marker.self).bundleURL.deletingLastPathComponent().appending(path: "LocalTunOwner")

    static func run(_ body: (SignedFixture) throws -> Void) throws {
        let fs = FileManager.default
        // 系统按不含符号链接的路径记录可执行文件。
        let base = try #require(realpath(fs.temporaryDirectory.path, nil))
        defer { free(base) }
        let root = URL(fileURLWithPath: String(cString: base)).appending(path: UUID().uuidString)
        try fs.createDirectory(at: root, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: root) }
        let program = root.appending(path: "Browser")
        try Data(source.utf8).write(to: root.appending(path: "Browser.c"))
        try execute("/usr/bin/cc", ["-Wall", "-Werror", "-o", program.path, program.path + ".c"])
        try body(SignedFixture(root: root, program: program))
    }

    /// 把程序放到目录内的 `path` 并签名。`target` 可以是 `path` 所在的应用包，此时签署整个包。
    @discardableResult
    func install(_ path: String, identifier: String, from program: URL? = nil, signing target: URL? = nil) throws -> URL {
        let copy = root.appending(path: path)
        try FileManager.default.createDirectory(at: copy.deletingLastPathComponent(), withIntermediateDirectories: true)
        try FileManager.default.copyItem(at: program ?? self.program, to: copy)
        try Self.execute("/usr/bin/codesign", ["--force", "--sign", "-", "--timestamp=none", "--identifier", identifier,
                                               (target ?? copy).path])
        return copy
    }

    private static func execute(_ tool: String, _ arguments: [String]) throws {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: tool)
        process.arguments = arguments
        try process.run()
        process.waitUntilExit()
        try #require(process.terminationStatus == 0)
    }

    /// 运行程序并以管道连接标准输入输出，`body` 返回后关闭输入并等待退出。
    static func launch(_ executable: URL, _ arguments: [String],
                       _ body: (Process, FileHandle, FileHandle) throws -> Void) throws {
        let process = Process(), input = Pipe(), output = Pipe()
        process.executableURL = executable
        process.arguments = arguments
        process.standardInput = input
        process.standardOutput = output
        try process.run()
        defer {
            try? input.fileHandleForWriting.close()
            process.waitUntilExit()
        }
        try body(process, input.fileHandleForWriting, output.fileHandleForReading)
    }

    static func line(from output: FileHandle) throws -> Data {
        var data = Data()
        while data.last != 10 {
            let chunk = output.availableData
            try #require(!chunk.isEmpty)
            data.append(chunk)
        }
        return data
    }

    private static let source = #"""
        #include <netdb.h>
        #include <signal.h>
        #include <spawn.h>
        #include <stdio.h>
        #include <stdlib.h>
        #include <string.h>
        #include <sys/socket.h>
        #include <sys/time.h>
        #include <sys/wait.h>
        #include <unistd.h>

        extern char **environ;
        static pid_t child;

        static void require(int ok) {
            if (!ok) exit(9);
        }

        static void wait_for_end(void) {
            fflush(stdout);
            while (getchar() != EOF) {}
        }

        static int open_socket(const char *host, const char *port, int listening) {
            struct addrinfo hints = {.ai_flags = AI_NUMERICHOST | AI_NUMERICSERV, .ai_socktype = SOCK_STREAM}, *address;
            int on = 1;
            require(!getaddrinfo(host, port, &hints, &address));
            int fd = socket(address->ai_family, SOCK_STREAM, 0);
            require(!setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on));
            require(!(listening ? bind : connect)(fd, address->ai_addr, address->ai_addrlen));
            require(!listening || !listen(fd, 8));
            freeaddrinfo(address);
            return fd;
        }

        struct end { char host[64], port[8]; };

        static struct end end_of(int fd, int remote) {
            struct sockaddr_storage address;
            socklen_t size = sizeof address;
            struct end end;
            require(!(remote ? getpeername : getsockname)(fd, (struct sockaddr *)&address, &size));
            require(!getnameinfo((struct sockaddr *)&address, size, end.host, sizeof end.host, end.port, sizeof end.port,
                                 NI_NUMERICHOST | NI_NUMERICSERV));
            return end;
        }

        // 六条回环连接，两端都留在本进程。前两条已发完请求，仍等着应答。
        static void hold_connections(void) {
            printf("{\"pid\":%d,\"flows\":[", getpid());
            for (int i = 0; i < 6; i++) {
                const char *host = i % 2 ? "127.0.0.1" : "::1";
                int server = open_socket(host, "0", 1);
                int app = open_socket(host, end_of(server, 0).port, 0);
                require(accept(server, NULL, NULL) >= 0);
                struct end local = end_of(app, 0), remote = end_of(app, 1);
                require(i > 1 || (write(app, "request", 7) == 7 && !shutdown(app, SHUT_WR)));
                printf("%s{\"srcIP\":\"%s\",\"srcPort\":%s,\"ip\":\"%s\",\"port\":%s}", i ? "," : "",
                       local.host, local.port, remote.host, remote.port);
            }
            puts("]}");
            wait_for_end();
        }

        // 监听入口端口，完成一次 SOCKS 问候。收到一行输入后放开端口，进程继续存活。
        static void serve(const char *port) {
            int server = open_socket("127.0.0.1", port, 1);
            struct end entry = end_of(server, 0);
            struct timeval opened;
            gettimeofday(&opened, NULL);
            int app = open_socket("127.0.0.1", entry.port, 0), peer = accept(server, NULL, NULL);
            char hello[3], reply[2];
            require(write(app, "\5\1\0", 3) == 3 && read(peer, hello, 3) == 3);
            require(write(peer, "\5\0", 2) == 2 && read(app, reply, 2) == 2);
            printf("{\"pid\":%d,\"srcPort\":%s,\"port\":%s,\"openedAtMs\":%lld}\n", getpid(), entry.port,
                   end_of(app, 0).port, opened.tv_sec * 1000LL + opened.tv_usec / 1000);
            fflush(stdout);
            if (getchar() == EOF) return;
            struct linger reset = {1, 0};
            require(!setsockopt(app, SOL_SOCKET, SO_LINGER, &reset, sizeof reset));
            require(!close(app) && !close(peer) && !close(server));
            puts("released");
            wait_for_end();
        }

        static void stop(int signal) {
            if (child > 0) kill(child, signal);
        }

        // 参数是程序路径和它的全部参数，包括第 0 个。
        static int host(char **command) {
            int status = 0;
            signal(SIGTERM, stop);
            require(!posix_spawn(&child, command[0], NULL, NULL, command + 1, environ));
            while (waitpid(child, &status, 0) < 0) {}
            return WIFEXITED(status) ? WEXITSTATUS(status) : 1;
        }

        int main(int argc, char **argv) {
            const char *behavior = argc > 2 ? argv[2] : "";
            if (!strcmp(behavior, "connect")) {
                hold_connections();
            } else if (!strcmp(behavior, "serve")) {
                serve(argv[3]);
            } else if (!strcmp(behavior, "spawn")) {
                return host(argv + 3);
            } else {
                printf("{\"pid\":%d}\n", getpid());
                wait_for_end();
            }
            return 0;
        }
        """#
}
