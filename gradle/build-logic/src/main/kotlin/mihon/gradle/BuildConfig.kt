package mihon.gradle

import org.gradle.api.Project

interface BuildConfig {
    val includeTelemetry: Boolean
    val enableUpdater: Boolean
    val enableCodeShrink: Boolean
    val includeDependencyInfo: Boolean
    // KMK -->
    val kmkArm64Only: Boolean
    // KMK <--
}

val Project.Config: BuildConfig get() = object : BuildConfig {
    override val includeTelemetry: Boolean = project.hasProperty("include-telemetry")
    override val enableUpdater: Boolean = project.hasProperty("enable-updater")
    override val enableCodeShrink: Boolean = !project.hasProperty("disable-code-shrink")
    override val includeDependencyInfo: Boolean = project.hasProperty("include-dependency-info")

    // KMK -->
    // Fork CI flag: restrict ABI splits to arm64-v8a (Samsung DeX) only.
    override val kmkArm64Only: Boolean = project.hasProperty("kmk-arm64-only")
    // KMK <--
}
