// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "SimpleTunnel",
    platforms: [.macOS(.v14)],
    products: [.executable(name: "SimpleTunnel", targets: ["SimpleTunnel"])],
    targets: [
        .executableTarget(name: "SimpleTunnel", resources: [.process("Resources")]),
        .testTarget(name: "SimpleTunnelTests", dependencies: ["SimpleTunnel"]),
    ]
)
