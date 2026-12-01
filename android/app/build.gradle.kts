plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "org.aateam.anilot"
    compileSdk = 34
    // Keep Gradle and cargo-ndk on the same NDK that Slint's Android renderer expects.
    ndkVersion = "30.0.16248370"

    defaultConfig {
        applicationId = "org.aateam.AniLot"
        minSdk = 26
        targetSdk = 34
        versionCode = (System.getenv("ANILOT_VERSION_CODE") ?: "11").toInt()
        versionName = System.getenv("ANILOT_VERSION_NAME") ?: "11.0.0"
    }

    sourceSets["main"].jniLibs.srcDirs("src/main/jniLibs")

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions { jvmTarget = "17" }
}

dependencies {
    implementation("androidx.media3:media3-exoplayer:1.4.1")
    implementation("androidx.media3:media3-exoplayer-hls:1.4.1")
    implementation("androidx.media3:media3-exoplayer-dash:1.4.1")
    implementation("androidx.media3:media3-datasource:1.4.1")
}
