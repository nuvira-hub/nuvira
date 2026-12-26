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
        versionName = "0.99.22"
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
        // Only the ABIs the Rust core is built for (rustAbis below): without this the
        // AndroidX native libraries would bring armeabi-v7a/x86 folders, and Play would
        // offer the app to phones where libnuvira_mobile.so is missing.
        ndk { abiFilters += providers.gradleProperty("nuviraAbis").orElse("arm64-v8a").get().split(",") }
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
        debug {
            // A debug build next to the store app on a phone (tests on the owner's phone):
            // -PnuviraIdSuffix=.gesturetest
            providers.gradleProperty("nuviraIdSuffix").orNull?.let { applicationIdSuffix = it }
        }
        release {
            signingConfig = signingConfigs.findByName("upload")
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            // Native debug symbols for Play's crash reports (functions and lines): in the
            // AAB (BUNDLE-METADATA) and as build/outputs/native-debug-symbols/release/
            // native-debug-symbols.zip; the libraries in the app are stripped.
            ndk { debugSymbolLevel = "FULL" }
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
            res.directories.add("build/generated/nuvira/res")
        }
    }
}

// The texts: the desktop's five languages (client/i18n), as assets/locales/*.json.
val copyLocales by tasks.registering(Sync::class) {
    from(rootDir.resolve("../../client/i18n/locales"))
    into(layout.buildDirectory.dir("generated/nuvira/assets/locales"))
}

// The few texts Android itself shows (the accessibility service's description in the
// system settings) as string resources, from the same locale files.
val androidStrings = mapOf("accessibility_description" to "mobile.accessibility_description")
val localeStrings by tasks.registering {
    val source = rootDir.resolve("../../client/i18n/locales")
    val out = layout.buildDirectory.dir("generated/nuvira/res").get().asFile
    inputs.dir(source)
    outputs.dir(out)
    doLast {
        fun escape(text: String) = text.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
            .replace("\\", "\\\\").replace("'", "\\'").replace("\"", "\\\"")
        for (lang in listOf("en", "it", "fr", "de", "es")) {
            @Suppress("UNCHECKED_CAST")
            val table = groovy.json.JsonSlurper().parse(source.resolve("$lang.json")) as Map<String, Any?>
            val dir = out.resolve(if (lang == "en") "values" else "values-$lang")
            dir.mkdirs()
            val lines = androidStrings.map { (name, key) ->
                val text = table[key] as? String ?: error("$lang.json: $key missing")
                "    <string name=\"$name\">${escape(text)}</string>"
            }
            dir.resolve("strings.xml").writeText(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<!-- Generated from client/i18n/locales. -->\n<resources>\n" +
                    lines.joinToString("\n") + "\n</resources>\n",
            )
        }
    }
}

// The Rust core (client/mobile) as libnuvira_mobile.so for each ABI: arm64-v8a for
// phones; add x86_64 for the emulator with -PnuviraAbis=arm64-v8a,x86_64.
val rustAbis = providers.gradleProperty("nuviraAbis").orElse("arm64-v8a").get().split(",")
val buildRust by tasks.registering(Exec::class) {
    val out = layout.buildDirectory.dir("rust/jniLibs").get().asFile
    workingDir = rootDir.resolve("../..")
    val ndk = androidComponents.sdkComponents.ndkDirectory
    doFirst { environment("ANDROID_NDK_HOME", ndk.get().asFile.path) }
    // Line tables and symbols kept here: the Android build strips the library it packs
    // and keeps them aside as the native debug symbols for Play (debugSymbolLevel).
    environment("CARGO_PROFILE_RELEASE_DEBUG", "line-tables-only")
    environment("CARGO_PROFILE_RELEASE_STRIP", "none")
    providers.environmentVariable("NUVIRA_ANDROID_TARGET_DIR").orNull?.let { environment("CARGO_TARGET_DIR", it) }
    val args = mutableListOf("cargo", "ndk", "--platform", "26", "-o", out.path)
    rustAbis.forEach { args += listOf("-t", it) }
    args += listOf("rustc", "--release", "-p", "nuvira-mobile", "--crate-type", "cdylib")
    // A build ID (the linker leaves it out otherwise): crash reports name it, and it ties
    // a crash to its native debug symbols.
    args += listOf("--", "-C", "link-arg=-Wl,--build-id=sha1")
    commandLine(args)
}

tasks.named("preBuild") {
    dependsOn(copyLocales, localeStrings, buildRust)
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
    // The tests on the computer (src/test): testDebugUnitTest.
    testImplementation("junit:junit:4.13.2")
    // The gesture tests (src/androidTest): on the emulator or a phone, connectedDebugAndroidTest.
    debugImplementation("androidx.compose.ui:ui-test-manifest")
    androidTestImplementation(composeBom)
    androidTestImplementation("androidx.compose.ui:ui-test-junit4")
    androidTestImplementation("androidx.test:runner:1.7.0")
    androidTestImplementation("androidx.test.ext:junit:1.3.0")
    // The session menu tests (src/androidTest SessionMenuTest, tools/mobile-session-tests.sh).
    androidTestImplementation("androidx.test:rules:1.7.0")
    androidTestImplementation("androidx.test.uiautomator:uiautomator:2.3.0")
}
