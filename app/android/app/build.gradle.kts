import java.io.FileInputStream
import java.util.Properties
import org.gradle.api.GradleException

plugins {
    id("com.android.application")
    // The Flutter Gradle Plugin must be applied after the Android and Kotlin Gradle plugins.
    id("dev.flutter.flutter-gradle-plugin")
}

android {
    namespace = "org.opendisplay.opendisplay_studio"
    compileSdk = flutter.compileSdkVersion
    ndkVersion = "28.2.13676358"

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    defaultConfig {
        // TODO: Specify your own unique Application ID (https://developer.android.com/studio/build/application-id.html).
        applicationId = "org.opendisplay.opendisplay_studio"
        // You can update the following values to match your application needs.
        // For more information, see: https://flutter.dev/to/review-gradle-config.
        minSdk = flutter.minSdkVersion
        targetSdk = flutter.targetSdkVersion
        // Uses the version code from pubspec.yaml. When using split APKs, 1000 * ABI_VERSION
        // is added automatically by Flutter. (https://developer.android.com/studio/build/configure-apk-splits#configure-APK-versions)
        // You can force using the value of versionCode by specifying the `-P force-version-code-ignoring-abi=true`
        // flag during build.
        versionCode = flutter.versionCode
        versionName = flutter.versionName
    }

    val keystoreProperties = Properties()
    val keystorePropertiesFile = rootProject.file("key.properties")
    if (keystorePropertiesFile.isFile) {
        FileInputStream(keystorePropertiesFile).use { keystoreProperties.load(it) }
    }

    fun releaseSigningValue(envKeys: List<String>, propKey: String): String? {
        for (key in envKeys) {
            val value = System.getenv(key)?.trim()
            if (!value.isNullOrEmpty()) return value
        }
        val prop = keystoreProperties.getProperty(propKey)?.trim()
        return if (prop.isNullOrEmpty()) null else prop
    }

    val releaseStoreFilePath = releaseSigningValue(
        listOf("ANDROID_RELEASE_KEYSTORE_PATH", "ANDROID_KEYSTORE_PATH"),
        "storeFile",
    )
    val releaseStorePassword = releaseSigningValue(
        listOf("ANDROID_RELEASE_KEYSTORE_PASSWORD", "ANDROID_KEYSTORE_PASSWORD"),
        "storePassword",
    )
    val releaseKeyAlias = releaseSigningValue(
        listOf("ANDROID_RELEASE_KEY_ALIAS", "ANDROID_KEY_ALIAS"),
        "keyAlias",
    )
    val releaseKeyPassword = releaseSigningValue(
        listOf("ANDROID_RELEASE_KEY_PASSWORD", "ANDROID_KEY_PASSWORD"),
        "keyPassword",
    )

    val releaseValues = listOf(
        releaseStoreFilePath,
        releaseStorePassword,
        releaseKeyAlias,
        releaseKeyPassword,
    )
    val anyReleaseSigningProvided = releaseValues.any { it != null }
    val allReleaseSigningProvided = releaseValues.all { it != null }
    val requireReleaseSigning = System.getenv("ANDROID_REQUIRE_RELEASE_SIGNING")
        ?.equals("true", ignoreCase = true) == true

    if ((anyReleaseSigningProvided || requireReleaseSigning) && !allReleaseSigningProvided) {
        throw GradleException(
            "Incomplete Android release signing configuration: provide all of " +
                "storeFile/ANDROID_RELEASE_KEYSTORE_PATH (or ANDROID_KEYSTORE_PATH), " +
                "storePassword/ANDROID_RELEASE_KEYSTORE_PASSWORD (or ANDROID_KEYSTORE_PASSWORD), " +
                "keyAlias/ANDROID_RELEASE_KEY_ALIAS (or ANDROID_KEY_ALIAS), and " +
                "keyPassword/ANDROID_RELEASE_KEY_PASSWORD (or ANDROID_KEY_PASSWORD)."
        )
    }

    signingConfigs {
        if (allReleaseSigningProvided) {
            val resolvedStoreFile = rootProject.file(releaseStoreFilePath!!)
            if (!resolvedStoreFile.isFile) {
                throw GradleException(
                    "Android release keystore file not found: ${resolvedStoreFile.absolutePath}"
                )
            }
            create("release") {
                storeFile = resolvedStoreFile
                storePassword = releaseStorePassword
                keyAlias = releaseKeyAlias
                keyPassword = releaseKeyPassword
            }
        }
    }

    buildTypes {
        release {
            // Load release keystore from app/android/key.properties or ANDROID_RELEASE_* /
            // ANDROID_KEYSTORE_* env vars; fall back cleanly to debug signing only for local
            // unsigned dev builds (fails closed when ANDROID_REQUIRE_RELEASE_SIGNING=true).
            signingConfig = if (allReleaseSigningProvided) {
                signingConfigs.getByName("release")
            } else {
                signingConfigs.getByName("debug")
            }
        }
    }
}

kotlin {
    compilerOptions {
        jvmTarget = org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17
    }
}

flutter {
    source = "../.."
}

dependencies {
    implementation("net.openhft:zero-allocation-hashing:0.16")
    testImplementation("junit:junit:4.13.2")
}
