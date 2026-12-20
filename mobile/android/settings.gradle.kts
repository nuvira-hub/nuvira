// NuviraHub for Android: the viewer app (this phone controls a computer).
// The Rust core (client/mobile) is built by the app's build with cargo-ndk.
pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "NuviraHub"
include(":app")
