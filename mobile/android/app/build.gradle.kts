plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

// The upload key for Google Play (Play App Signing): only in the CI's secrets or the
// owner's global gradle.properties, never in git. Without it: unsigned release.
fun secret(name: String) = providers.gradleProperty(name).orElse(providers.environmentVariable(name))
val uploadStoreFile = secret("NUVIRA_UPLOAD_STORE_FILE")
val uploadStorePassword = secret("NUVIRA_UPLOAD_STORE_PASSWORD")
val uploadKeyAlias = secret("NUVIRA_UPLOAD_KEY_ALIAS")
val uploadKeyPassword = secret("NUVIRA_UPLOAD_KEY_PASSWORD")

android {
    namespace = "dev.nuvirahub.app"
    compileSdk = 36
    ndkVersion = "29.0.14206865"

    defaultConfig {
        applicationId = "dev.nuvirahub.app"
        minSdk = 26
        targetSdk = 36
        // The CI gives its run number; local builds are 1.
        versionCode = providers.environmentVariable("NUVIRA_BUILD_NUMBER").orElse("1").get().toInt()
        versionName = "0.1.0"
    }

    signingConfigs {
        if (uploadStoreFile.isPresent && file(uploadStoreFile.get()).exists()) {
            create("upload") {
                storeFile = file(uploadStoreFile.get())
                storePassword = uploadStorePassword.get()
                keyAlias = uploadKeyAlias.get()
                keyPassword = uploadKeyPassword.get()
            }
        }
    }

    buildTypes {
        release {
            signingConfig = signingConfigs.findByName("upload")
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
        }
    }

    buildFeatures {
        compose = true
        buildConfig = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    sourceSets {
        getByName("main") {
            jniLibs.directories.add("build/rust/jniLibs")
            assets.directories.add("build/generated/nuvira/assets")
        }
    }

    packaging {
        // The Rust library is stripped by cargo already.
        jniLibs.keepDebugSymbols += "**/libnuvira_mobile.so"
    }
}

// The texts: the desktop's five languages (client/i18n), as assets/locales/*.json.
val copyLocales by tasks.registering(Sync::class) {
    from(rootDir.resolve("../../client/i18n/locales"))
    into(layout.buildDirectory.dir("generated/nuvira/assets/locales"))
}

// The Rust core (client/mobile) as libnuvira_mobile.so for each ABI: arm64-v8a for
// phones; add x86_64 for the emulator with -PnuviraAbis=arm64-v8a,x86_64.
val rustAbis = providers.gradleProperty("nuviraAbis").orElse("arm64-v8a").get().split(",")
val buildRust by tasks.registering(Exec::class) {
    val out = layout.buildDirectory.dir("rust/jniLibs").get().asFile
    workingDir = rootDir.resolve("../..")
    val ndk = androidComponents.sdkComponents.ndkDirectory
    doFirst { environment("ANDROID_NDK_HOME", ndk.get().asFile.path) }
    // Small library: no debug information, symbols stripped.
    environment("CARGO_PROFILE_RELEASE_DEBUG", "0")
    environment("CARGO_PROFILE_RELEASE_STRIP", "symbols")
    providers.environmentVariable("NUVIRA_ANDROID_TARGET_DIR").orNull?.let { environment("CARGO_TARGET_DIR", it) }
    val args = mutableListOf("cargo", "ndk", "--platform", "26", "-o", out.path)
    rustAbis.forEach { args += listOf("-t", it) }
    args += listOf("rustc", "--release", "-p", "nuvira-mobile", "--crate-type", "cdylib")
    commandLine(args)
}

tasks.named("preBuild") {
    dependsOn(copyLocales, buildRust)
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2025.12.00")
    implementation(composeBom)
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-core")
    implementation("androidx.activity:activity-compose:1.12.1")
    implementation("androidx.core:core-ktx:1.17.0")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.10.0")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.10.0")
    implementation("androidx.browser:browser:1.9.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
}
