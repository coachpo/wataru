// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "Wataru",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "Wataru", targets: ["Wataru"]),
        .executable(name: "WataruNetwork", targets: ["WataruNetwork"]),
        .executable(name: "LocalTunService", targets: ["LocalTunService"]),
        .executable(name: "LocalTunOwner", targets: ["LocalTunOwner"]),
    ],
    targets: [
        .target(name: "LocalTunIPC"),
        .executableTarget(name: "LocalTunService", dependencies: ["LocalTunIPC"]),
        .executableTarget(name: "LocalTunOwner"),
        .executableTarget(name: "Wataru", dependencies: ["LocalTunIPC"], resources: [.process("Resources")]),
        .executableTarget(
            name: "WataruNetwork", path: "Extensions",
            exclude: ["Info.plist", "App.entitlements", "Network.entitlements"]
        ),
        .testTarget(name: "WataruTests", dependencies: ["Wataru"]),
        .testTarget(name: "LocalTunServiceTests", dependencies: ["LocalTunService", "LocalTunIPC"]),
        .testTarget(name: "LocalTunOwnerTests", dependencies: ["LocalTunOwner"]),
        .testTarget(name: "WataruNetworkTests", dependencies: ["WataruNetwork"]),
    ]
)
