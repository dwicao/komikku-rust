package tachiyomi.macrobenchmark

import androidx.benchmark.macro.junit4.BaselineProfileRule
import androidx.test.uiautomator.By
import androidx.test.uiautomator.Until
import org.junit.Rule
import org.junit.Test

class BaselineProfileGenerator {

    @get:Rule
    val baselineProfileRule = BaselineProfileRule()

    @Test
    fun generate() = baselineProfileRule.collect(
        packageName = "app.komikku.benchmark",
        profileBlock = {
            pressHome()
            startActivityAndWait()

            fun clickText(label: String, timeoutMs: Long = 5_000) {
                if (device.wait(Until.hasObject(By.text(label)), timeoutMs)) {
                    device.findObject(By.text(label))?.click()
                    device.waitForIdle()
                }
            }

            clickText("Updates")
            clickText("History")
            clickText("Browse")
            clickText("More")
            clickText("Settings")
        },
    )
}
