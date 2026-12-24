// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "TwinFerry",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "TwinFerry", targets: ["TwinFerry"]),
        .executable(name: "TwinFerryNetwork", targets: ["TwinFerryNetwork"]),
    ],
    targets: [
        .executableTarget(name: "TwinFerry", resources: [.process("Resources")]),
        .executableTarget(
            name: "TwinFerryNetwork", path: "Extensions",
            exclude: ["Info.plist", "App.entitlements", "Network.entitlements"]
        ),
        .testTarget(name: "TwinFerryTests", dependencies: ["TwinFerry"]),
        .testTarget(name: "TwinFerryNetworkTests", dependencies: ["TwinFerryNetwork"]),
    ]
)
