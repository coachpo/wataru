// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "TwinFerry",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "TwinFerry", targets: ["TwinFerry"]),
        .executable(name: "TwinFerryNetwork", targets: ["TwinFerryNetwork"]),
        .executable(name: "LocalTunService", targets: ["LocalTunService"]),
        .executable(name: "LocalTunOwner", targets: ["LocalTunOwner"]),
    ],
    targets: [
        .target(name: "LocalTunIPC"),
        .executableTarget(name: "LocalTunService", dependencies: ["LocalTunIPC"]),
        .executableTarget(name: "LocalTunOwner"),
        .executableTarget(name: "TwinFerry", dependencies: ["LocalTunIPC"], resources: [.process("Resources")]),
        .executableTarget(
            name: "TwinFerryNetwork", path: "Extensions",
            exclude: ["Info.plist", "App.entitlements", "Network.entitlements"]
        ),
        .testTarget(name: "TwinFerryTests", dependencies: ["TwinFerry"]),
        .testTarget(name: "LocalTunServiceTests", dependencies: ["LocalTunService", "LocalTunIPC"]),
        .testTarget(name: "LocalTunOwnerTests", dependencies: ["LocalTunOwner"]),
        .testTarget(name: "TwinFerryNetworkTests", dependencies: ["TwinFerryNetwork"]),
    ]
)
