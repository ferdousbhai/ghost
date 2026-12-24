// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "GhostMac",
    platforms: [
        .macOS(.v15)
    ],
    products: [
        .library(name: "GhostCore", targets: ["GhostCore"]),
        .executable(name: "ghost-apple", targets: ["GhostApple"]),
        .executable(name: "GhostApp", targets: ["GhostApp"]),
    ],
    dependencies: [],
    targets: [
        .target(
            name: "GhostCore",
            dependencies: [],
            linkerSettings: [
                .linkedLibrary("sqlite3")
            ]
        ),
        .executableTarget(
            name: "GhostApple",
            dependencies: ["GhostCore"]
        ),
        .executableTarget(
            name: "GhostApp",
            dependencies: ["GhostCore"]
        ),
        .testTarget(
            name: "GhostMacTests",
            dependencies: ["GhostCore"]
        ),
    ],
    swiftLanguageModes: [.v5]
)
