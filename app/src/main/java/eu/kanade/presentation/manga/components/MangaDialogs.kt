package eu.kanade.presentation.manga.components

import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.DpSize
import androidx.compose.ui.unit.dp
import dev.icerock.moko.resources.StringResource
import kotlinx.collections.immutable.toImmutableList
import tachiyomi.core.common.preference.CheckboxState
import tachiyomi.domain.manga.interactor.FetchInterval
import tachiyomi.i18n.MR
import tachiyomi.i18n.kmk.KMR
import tachiyomi.presentation.core.components.LabeledCheckbox
import tachiyomi.presentation.core.components.WheelTextPicker
import tachiyomi.presentation.core.components.material.padding
import tachiyomi.presentation.core.i18n.pluralStringResource
import tachiyomi.presentation.core.i18n.stringResource
import java.time.Instant
import java.time.temporal.ChronoUnit
import kotlin.math.absoluteValue

@Composable
fun DeleteChaptersDialog(
    onDismissRequest: () -> Unit,
    onConfirm: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = onDismissRequest,
        dismissButton = {
            TextButton(onClick = onDismissRequest) {
                Text(text = stringResource(MR.strings.action_cancel))
            }
        },
        confirmButton = {
            TextButton(
                onClick = {
                    onDismissRequest()
                    onConfirm()
                },
            ) {
                Text(text = stringResource(MR.strings.action_ok))
            }
        },
        title = {
            Text(text = stringResource(MR.strings.are_you_sure))
        },
        text = {
            Text(text = stringResource(MR.strings.confirm_delete_chapters))
        },
    )
}

// KMK -->
@Composable
fun ClearMangaDialog(
    onDismissRequest: () -> Unit,
    onConfirm: (Boolean, Boolean) -> Unit,
) {
    var list by remember {
        mutableStateOf(
            buildList<CheckboxState.State<StringResource>> {
                add(CheckboxState.State.None(KMR.strings.downloaded_data))
                add(CheckboxState.State.None(KMR.strings.chapters_from_database))
            },
        )
    }
    AlertDialog(
        onDismissRequest = onDismissRequest,
        dismissButton = {
            TextButton(onClick = onDismissRequest) {
                Text(text = stringResource(MR.strings.action_cancel))
            }
        },
        confirmButton = {
            TextButton(
                enabled = list.any { it.isChecked },
                onClick = {
                    onDismissRequest()
                    onConfirm(
                        list[0].isChecked,
                        list[1].isChecked,
                    )
                },
            ) {
                Text(text = stringResource(MR.strings.action_ok))
            }
        },
        title = {
            Text(text = stringResource(MR.strings.action_remove))
        },
        text = {
            Column {
                list.forEachIndexed { index, state ->
                    LabeledCheckbox(
                        label = stringResource(state.value),
                        checked = state.isChecked,
                        onCheckedChange = {
                            val mutableList = list.toMutableList()
                            mutableList[index] = state.next() as CheckboxState.State<StringResource>
                            list = mutableList.toList()
                        },
                    )
                }
            }
        },
    )
}
// KMK <--

@Composable
fun SetIntervalDialog(
    interval: Int,
    nextUpdate: Instant?,
    onDismissRequest: () -> Unit,
    onValueChanged: ((Int) -> Unit)? = null,
) {
    var selectedInterval by rememberSaveable { mutableIntStateOf(if (interval < 0) -interval else 0) }

    val nextUpdateDays = remember(nextUpdate) {
        return@remember if (nextUpdate != null) {
            val now = Instant.now()
            now.until(nextUpdate, ChronoUnit.DAYS).toInt().coerceAtLeast(0)
        } else {
            null
        }
    }

    AlertDialog(
        onDismissRequest = onDismissRequest,
        title = { Text(stringResource(MR.strings.pref_library_update_smart_update)) },
        text = {
            Column {
                if (nextUpdateDays != null && nextUpdateDays >= 0 && interval >= 0) {
                    Text(
                        stringResource(
                            MR.strings.manga_interval_expected_update,
                            pluralStringResource(
                                MR.plurals.day,
                                count = nextUpdateDays,
                                nextUpdateDays,
                            ),
                            pluralStringResource(
                                MR.plurals.day,
                                count = interval.absoluteValue,
                                interval.absoluteValue,
                            ),
                        ),
                    )
                } else {
                    Text(
                        stringResource(MR.strings.manga_interval_expected_update_null),
                    )
                }
                Spacer(Modifier.height(MaterialTheme.padding.small))

                // KMK -->
                // Custom intervals are enabled for all build types (no `isReleaseBuildType` gate)
                // KMK <--
                if (onValueChanged != null) {
                    Text(stringResource(MR.strings.manga_interval_custom_amount))

                    BoxWithConstraints(
                        modifier = Modifier.fillMaxWidth(),
                        contentAlignment = Alignment.Center,
                    ) {
                        val size = DpSize(width = maxWidth / 2, height = 128.dp)
                        val items =
                            // KMK -->
                            (
                                listOf(stringResource(MR.strings.action_disable)) +
                                    // KMK <--
                                    (0..FetchInterval.MAX_INTERVAL)
                                        .map {
                                            if (it == 0) {
                                                stringResource(MR.strings.label_default)
                                            } else {
                                                it.toString()
                                            }
                                        }
                                )
                                .toImmutableList()
                        WheelTextPicker(
                            items = items,
                            size = size,
                            startIndex = (
                                selectedInterval +
                                    // KMK -->
                                    1
                                ).takeIf { selectedInterval != FetchInterval.MANUAL_DISABLE } ?: 0,
                            // KMK <--
                            onSelectionChanged = { idx ->
                                selectedInterval = (
                                    idx -
                                        // KMK -->
                                        1
                                    ).takeIf { idx != 0 } ?: FetchInterval.MANUAL_DISABLE
                                // KMK <--
                            },
                        )
                    }
                }
            }
        },
        dismissButton = {
            TextButton(onClick = onDismissRequest) {
                Text(text = stringResource(MR.strings.action_cancel))
            }
        },
        confirmButton = {
            TextButton(onClick = {
                onValueChanged?.invoke(selectedInterval)
                onDismissRequest()
            }) {
                Text(text = stringResource(MR.strings.action_ok))
            }
        },
    )
}

// KMK -->
data class DownloadRangePreview(
    val count: Int,
    val firstChapterName: String?,
    val lastChapterName: String?,
    val totalShownCount: Int,
    val alreadyDownloadedCount: Int,
    val readExcludedCount: Int,
    val hiddenByFiltersCount: Int,
)

@Composable
fun DownloadRangeDialog(
    onDismissRequest: () -> Unit,
    previewProvider: (from: Int?, to: Int?, unreadOnly: Boolean) -> DownloadRangePreview?,
    onConfirm: (from: Int, to: Int, unreadOnly: Boolean) -> Unit,
) {
    var fromText by rememberSaveable { mutableStateOf("") }
    var toText by rememberSaveable { mutableStateOf("") }
    // An explicitly typed range means "these chapters": default to
    // downloading read chapters too instead of silently skipping them.
    var onlyUnread by rememberSaveable { mutableStateOf(false) }

    // Chapter numbers as shown in the chapter list; 0 is allowed for
    // 0-based sources. Matching itself is resilient — see domain
    // resolveChaptersInRange.
    val from = fromText.trim().toIntOrNull()
    val to = toText.trim().toIntOrNull()
    val rangeValid = from != null && to != null && from >= 0 && from <= to
    val preview = if (from != null && to != null && from >= 0 && from <= to) {
        previewProvider(from, to, onlyUnread)
    } else {
        null
    }
    val showInvalidHint = (fromText.isNotBlank() || toText.isNotBlank()) && !rangeValid

    AlertDialog(
        onDismissRequest = onDismissRequest,
        dismissButton = {
            TextButton(onClick = onDismissRequest) {
                Text(text = stringResource(MR.strings.action_cancel))
            }
        },
        confirmButton = {
            TextButton(
                enabled = rangeValid && preview != null && preview.count > 0,
                onClick = {
                    onDismissRequest()
                    if (from != null && to != null) {
                        onConfirm(from, to, onlyUnread)
                    }
                },
            ) {
                Text(text = stringResource(MR.strings.action_ok))
            }
        },
        title = {
            Text(text = stringResource(KMR.strings.download_range_title))
        },
        text = {
            Column {
                OutlinedTextField(
                    value = fromText,
                    onValueChange = { fromText = it },
                    label = { Text(text = stringResource(KMR.strings.download_range_from)) },
                    singleLine = true,
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                    modifier = Modifier.fillMaxWidth(),
                )
                Spacer(modifier = Modifier.height(12.dp))
                OutlinedTextField(
                    value = toText,
                    onValueChange = { toText = it },
                    label = { Text(text = stringResource(KMR.strings.download_range_to)) },
                    singleLine = true,
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                    modifier = Modifier.fillMaxWidth(),
                )
                Spacer(modifier = Modifier.height(12.dp))
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        text = stringResource(KMR.strings.download_range_only_unread),
                        modifier = Modifier.weight(1f),
                    )
                    Switch(
                        checked = onlyUnread,
                        onCheckedChange = { onlyUnread = it },
                    )
                }
                if (showInvalidHint) {
                    Spacer(modifier = Modifier.height(12.dp))
                    Text(
                        text = stringResource(KMR.strings.download_range_invalid),
                        color = MaterialTheme.colorScheme.error,
                    )
                }
                if (preview != null) {
                    Spacer(modifier = Modifier.height(12.dp))
                    Text(
                        text = pluralStringResource(
                            KMR.plurals.download_range_shown,
                            count = preview.totalShownCount,
                            preview.totalShownCount,
                        ),
                    )
                    Text(
                        text = pluralStringResource(
                            KMR.plurals.download_range_will_download,
                            count = preview.count,
                            preview.count,
                        ),
                    )
                    val firstName = preview.firstChapterName
                    val lastName = preview.lastChapterName
                    if (firstName != null && lastName != null) {
                        Text(
                            text = stringResource(
                                KMR.strings.download_range_between,
                                firstName,
                                lastName,
                            ),
                        )
                    }
                    if (preview.alreadyDownloadedCount > 0) {
                        Text(
                            text = pluralStringResource(
                                KMR.plurals.download_range_already_downloaded,
                                count = preview.alreadyDownloadedCount,
                                preview.alreadyDownloadedCount,
                            ),
                        )
                    }
                    if (preview.readExcludedCount > 0) {
                        Text(
                            text = pluralStringResource(
                                KMR.plurals.download_range_read_skipped,
                                count = preview.readExcludedCount,
                                preview.readExcludedCount,
                            ),
                        )
                    }
                    if (preview.hiddenByFiltersCount > 0) {
                        Text(
                            text = pluralStringResource(
                                KMR.plurals.download_range_hidden_by_filters,
                                count = preview.hiddenByFiltersCount,
                                preview.hiddenByFiltersCount,
                            ),
                        )
                    }
                }
            }
        },
    )
}
// KMK <--
