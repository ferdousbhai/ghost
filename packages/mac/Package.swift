// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "GhostMac",
    platforms: [
        .macOS(.v15)
    ],
    products: [
        .library(name: "GhostCore", targets: ["GhostCore"]),
        .executable(name: "icloud", targets: ["icloud"]),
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
            name: "icloud",
            dependencies: ["GhostCore"]
        ),
        .executableTarget(
            name: "GhostApp",
            dependencies: ["GhostCore"]
        ),
        .testTarget(
            name: "GhostMacTests",
            dependencies: ["GhostCore"],
            resources: [.copy("Fixtures")]
        ),
    ],
    swiftLanguageModes: [.v5]
)
