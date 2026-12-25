import Darwin

/// 只用 waitpid 回收自己启动的子进程。超时期间不允许其他回调抢先回收和复用 PID。
enum NetworkCommand {
    static func run(_ path: String, _ arguments: [String], until deadline: ContinuousClock.Instant) throws {
        guard path == "/sbin/ifconfig" || path == "/sbin/route" else { throw NetworkFault.scope }
        var attrs: posix_spawnattr_t?
        var files: posix_spawn_file_actions_t?
        guard posix_spawnattr_init(&attrs) == 0 else { throw NetworkFault.unavailable }
        defer { posix_spawnattr_destroy(&attrs) }
        guard posix_spawn_file_actions_init(&files) == 0 else { throw NetworkFault.unavailable }
        defer { posix_spawn_file_actions_destroy(&files) }
        guard posix_spawnattr_setflags(&attrs, Int16(POSIX_SPAWN_CLOEXEC_DEFAULT)) == 0 else {
            throw NetworkFault.unavailable
        }
        for fd in [STDIN_FILENO, STDOUT_FILENO, STDERR_FILENO] {
            guard posix_spawn_file_actions_addopen(&files, fd, "/dev/null", O_RDWR, 0) == 0 else {
                throw NetworkFault.unavailable
            }
        }
        var argv = ([path] + arguments).map { strdup($0) }
        let environment: [String] = ["PATH=/usr/bin:/bin:/usr/sbin:/sbin", "LC_ALL=C"]
        var env = environment.map { strdup($0) }
        defer { for ptr in argv + env { free(ptr) } }
        guard !argv.contains(nil), !env.contains(nil) else { throw NetworkFault.unavailable }
        argv.append(nil)
        env.append(nil)
        var pid: pid_t = -1
        guard ContinuousClock.now < deadline else { throw NetworkFault.timeout }
        guard posix_spawn(&pid, path, &files, &attrs, &argv, &env) == 0, pid > 0 else {
            throw NetworkFault.unavailable
        }
        try wait(until: deadline, poll: { blocking in
            var status: Int32 = 0
            while true {
                let child = waitpid(pid, &status, blocking ? 0 : WNOHANG)
                if child == pid { return status }
                if child == 0 { return nil }
                guard errno == EINTR else { throw NetworkFault.unavailable }
            }
        }, send: { _ = kill(pid, $0) })
    }

    /// 每次超时先尝试正常结束；忽略 TERM 的本次子进程必须确认退出后才能回收接口。
    static func wait(until deadline: ContinuousClock.Instant,
                     poll: (Bool) throws -> Int32?, send: (Int32) -> Void,
                     now: () -> ContinuousClock.Instant = { .now },
                     pause: () -> Void = { _ = usleep(3000) }) throws {
        while now() < deadline {
            if let status = try poll(false) {
                guard status == 0 else { throw NetworkFault.unavailable }
                return
            }
            pause()
        }
        if try poll(false) == nil {
            send(SIGTERM)
            let grace = now() + .milliseconds(250)
            while now() < grace {
                if try poll(false) != nil { throw NetworkFault.timeout }
                pause()
            }
            if try poll(false) == nil {
                send(SIGKILL)
                _ = try poll(true)
            }
        }
        throw NetworkFault.timeout
    }
}
