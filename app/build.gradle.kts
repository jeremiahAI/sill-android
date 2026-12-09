plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

android {
    namespace = "me.saffer.sill.android"
    compileSdk = 37
    ndkVersion = "27.1.12297006"

    defaultConfig {
        applicationId = "me.saffer.sill.android"
        // Android 10: TLS 1.3 and ALPN on SSLSocket (Conscrypt), which the doors require.
        minSdk = 29
        targetSdk = 36
        // CI passes the run number as SILL_VERSION_CODE so every release installs over the last.
        versionCode = System.getenv("SILL_VERSION_CODE")?.toIntOrNull() ?: 1
        // One version for every Sill app (docs/release-checklist.md): the Mac's floor reads it.
        versionName = "0.6.2"
    }

    // Release signing: a keystore named by SILL_KEYSTORE_FILE (with SILL_KEYSTORE_PASSWORD,
    // SILL_KEY_ALIAS and SILL_KEY_PASSWORD), as the release workflow sets from the repository's
    // secrets. Without it, a local release build signs with the debug key.
    val releaseKeystore = System.getenv("SILL_KEYSTORE_FILE")?.takeIf { it.isNotBlank() }?.let { file(it) }
    signingConfigs {
        if (releaseKeystore != null) {
            create("release") {
                storeFile = releaseKeystore
                storePassword = System.getenv("SILL_KEYSTORE_PASSWORD")
                keyAlias = System.getenv("SILL_KEY_ALIAS")
                keyPassword = System.getenv("SILL_KEY_PASSWORD")
            }
        }
    }

    buildTypes {
        debug {
            // -PsillIdSuffix=.dev installs a test build beside the released app, with its own data.
            (project.findProperty("sillIdSuffix") as String?)?.let { applicationIdSuffix = it }
        }
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            signingConfig = signingConfigs.findByName("release") ?: signingConfigs.getByName("debug")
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
    testOptions {
        unitTests.isReturnDefaultValues = true
    }
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2026.09.00")
    implementation(composeBom)
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-extended:1.7.8")
    implementation("androidx.compose.ui:ui-tooling-preview")
    debugImplementation("androidx.compose.ui:ui-tooling")
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.core:core-ktx:1.19.1")
    implementation("androidx.window:window:1.5.1")
    // The QR scanner: Google's code scanner UI, which needs no camera permission.
    implementation("com.google.android.gms:play-services-code-scanner:16.1.0")

    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20260814")
}

// A single release Rust library serves debug and release; Gradle's inputs/outputs skip cargo
// entirely when sources and the three available packaged ABIs are unchanged. No Maven/native plugin needed.
abstract class BuildQuic : Exec() {
    @get:OutputDirectory abstract val jniLibs: DirectoryProperty
}
val buildQuic by tasks.registering(BuildQuic::class) {
    val crate = rootProject.layout.projectDirectory.dir("quic")
    jniLibs.set(layout.buildDirectory.dir("generated/quicJniLibs"))
    inputs.files(crate.file("Cargo.toml"), crate.file("Cargo.lock"))
    inputs.dir(crate.dir("src"))
    inputs.property("ndkVersion", provider { android.ndkVersion })
    val ndkHome = providers.environmentVariable("ANDROID_NDK_HOME").orElse(
        androidComponents.sdkComponents.ndkDirectory.map { it.asFile.absolutePath })
    inputs.property("ndkHome", ndkHome)
    workingDir(crate)
    val cargo = System.getenv("CARGO") ?: File(System.getProperty("user.home"), ".cargo/bin/cargo").let { if (it.isFile) it.absolutePath else "cargo" }
    // armv7-linux-androideabi is not installed (thumbv7neon is a different target).
    // armeabi-v7a devices use the LinkageError fallback until that target is available.
    val offline = gradle.startParameter.isOffline
    doFirst {
        environment("ANDROID_NDK_HOME", ndkHome.get())
        commandLine(cargo, "ndk", "-t", "arm64-v8a", "-t", "x86", "-t", "x86_64", "--platform", "29", "-o", jniLibs.get().asFile.absolutePath,
            *listOfNotNull("build", "--release", "--locked", "--offline".takeIf { offline }).toTypedArray())
    }
}
androidComponents.onVariants { variant ->
    // Register only as generated: AGP tracks the output and its producing task together.
    // JNI merging/packaging consumes it; compiling JVM tests does not.
    variant.sources.jniLibs?.addGeneratedSourceDirectory(buildQuic) { it.jniLibs }
}
