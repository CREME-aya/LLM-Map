plugins {
    kotlin("jvm") version "2.1.20"
    kotlin("plugin.serialization") version "2.1.20"
}

repositories {
    mavenCentral()
}

kotlin {
    jvmToolchain(21)
}

dependencies {
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.10.1")
    implementation("org.jetbrains.kotlinx:kotlinx-serialization-json:1.8.0")

    testImplementation(kotlin("test-junit5"))
    testImplementation("org.jetbrains.kotlinx:kotlinx-coroutines-test:1.10.1")
    testRuntimeOnly("org.junit.platform:junit-platform-launcher")
}

tasks.test {
    useJUnitPlatform()
    val repoRoot = file("../../..").canonicalFile
    val nativeLibDir = (findProperty("dcCoreLibDir") as String?)
        ?: System.getenv("DC_CORE_LIB_DIR")
        ?: File(repoRoot, "core-rust/target/debug").canonicalFile.absolutePath
    systemProperty("java.library.path", nativeLibDir)
    systemProperty("dc.core.nativeLibDir", nativeLibDir)
    systemProperty("dc.core.repoRoot", repoRoot.absolutePath)
    jvmArgs("-Xcheck:jni")
    testLogging {
        events("passed", "skipped", "failed")
    }
}
