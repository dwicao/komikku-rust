package tachiyomi.data

import app.cash.sqldelight.ColumnAdapter
import eu.kanade.tachiyomi.source.model.UpdateStrategy
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import java.util.Date

object DateColumnAdapter : ColumnAdapter<Date, Long> {
    override fun decode(databaseValue: Long): Date = Date(databaseValue)
    override fun encode(value: Date): Long = value.time
}

private const val LIST_OF_STRINGS_SEPARATOR = ", "
object StringListColumnAdapter : ColumnAdapter<List<String>, String> {
    override fun decode(databaseValue: String) = if (databaseValue.isEmpty()) {
        emptyList()
    } else {
        databaseValue.split(LIST_OF_STRINGS_SEPARATOR)
    }
    override fun encode(value: List<String>) = value.joinToString(
        separator = LIST_OF_STRINGS_SEPARATOR,
    )
}

object UpdateStrategyColumnAdapter : ColumnAdapter<UpdateStrategy, Long> {
    override fun decode(databaseValue: Long): UpdateStrategy =
        UpdateStrategy.entries.getOrElse(databaseValue.toInt()) { UpdateStrategy.ALWAYS_UPDATE }

    override fun encode(value: UpdateStrategy): Long = value.ordinal.toLong()
}

object MemoColumnAdapter : ColumnAdapter<JsonObject, ByteArray> {
    // KMK -->
    // Most chapters carry the default "{}" memo: skip the JSON parser
    // (and its string allocation) for the overwhelmingly common case.
    // KMK <--
    private val emptyMemo = byteArrayOf(0x7B, 0x7D) // "{}"
    private val emptyJsonObject = JsonObject(emptyMap())

    override fun decode(databaseValue: ByteArray): JsonObject {
        // KMK -->
        if (databaseValue.isEmpty() || databaseValue.contentEquals(emptyMemo)) {
            return emptyJsonObject
        }
        // KMK <--
        return Json.decodeFromString<JsonObject>(databaseValue.decodeToString())
    }

    override fun encode(value: JsonObject): ByteArray {
        // KMK -->
        if (value.isEmpty()) return emptyMemo
        // KMK <--
        return value.toString().encodeToByteArray()
    }
}
