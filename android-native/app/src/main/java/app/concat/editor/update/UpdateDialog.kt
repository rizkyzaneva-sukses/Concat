// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Rizky Zaneva

package app.concat.editor.update

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import app.concat.editor.ui.Palette
import app.concat.editor.ui.theme.ConcatColors
import java.io.File
import kotlinx.coroutines.launch

/**
 * Material3 dialog presenting a newer Concat release with its changelog,
 * 1-click APK download progress bar, SHA-256 verification feedback, and
 * system installer handoff.
 */
@Composable
fun UpdateDialog(
    release: AppUpdater.UpdateRelease,
    onDismiss: () -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var downloading by remember(release.tag) { mutableStateOf(false) }
    var progress by remember(release.tag) { mutableStateOf<Float?>(null) }
    var downloadedApk by remember(release.tag) { mutableStateOf<File?>(null) }
    var errorMessage by remember(release.tag) { mutableStateOf<String?>(null) }
    var infoMessage by remember(release.tag) { mutableStateOf<String?>(null) }

    fun launchInstall(apk: File) {
        when (val outcome = AppUpdater.installApk(context, apk)) {
            AppUpdater.InstallOutcome.Launched -> {
                errorMessage = null
                infoMessage = null
                onDismiss()
            }
            AppUpdater.InstallOutcome.NeedsUnknownSourcesPermission -> {
                errorMessage = null
                infoMessage =
                    "Izinkan pemasangan dari sumber ini di Pengaturan Android, lalu ketuk Pasang Sekarang."
            }
            is AppUpdater.InstallOutcome.Error -> {
                infoMessage = null
                errorMessage = outcome.message
            }
        }
    }

    AlertDialog(
        onDismissRequest = {
            if (!downloading) onDismiss()
        },
        containerColor = Palette.surface,
        titleContentColor = Palette.text,
        textContentColor = Palette.text,
        title = {
            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Text(
                    text = "Pembaruan Tersedia",
                    color = Palette.text,
                    fontSize = 18.sp,
                    fontWeight = FontWeight.SemiBold,
                )
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Box(
                        modifier = Modifier
                            .clip(RoundedCornerShape(6.dp))
                            .background(ConcatColors.accentSoft)
                            .padding(horizontal = 8.dp, vertical = 3.dp),
                    ) {
                        Text(
                            text = "v${release.version}",
                            color = Palette.accent,
                            fontSize = 12.sp,
                            fontWeight = FontWeight.SemiBold,
                        )
                    }
                    if (release.publishedAt.isNotBlank()) {
                        Text(
                            text = release.publishedAt,
                            color = Palette.muted,
                            fontSize = 12.sp,
                        )
                    }
                }
            }
        },
        text = {
            Column(
                modifier = Modifier.fillMaxWidth(),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Text(
                    text = "Apa yang baru",
                    color = Palette.muted,
                    fontSize = 12.sp,
                    fontWeight = FontWeight.SemiBold,
                )
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .heightIn(min = 56.dp, max = 220.dp)
                        .clip(RoundedCornerShape(10.dp))
                        .background(Palette.raised)
                        .padding(12.dp)
                        .verticalScroll(rememberScrollState()),
                ) {
                    Text(
                        text = release.notes.ifBlank {
                            "Peningkatan performa, stabilitas, dan perbaikan bug."
                        },
                        color = Palette.text,
                        fontSize = 13.sp,
                        lineHeight = 19.sp,
                    )
                }

                if (downloading) {
                    Column(
                        modifier = Modifier.fillMaxWidth(),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        val fraction = progress
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Text(
                                text = "Mengunduh pembaruan...",
                                color = Palette.muted,
                                fontSize = 12.sp,
                            )
                            if (fraction != null) {
                                Text(
                                    text = "${(fraction * 100).toInt()}%",
                                    color = Palette.accent,
                                    fontSize = 12.sp,
                                    fontWeight = FontWeight.SemiBold,
                                )
                            }
                        }
                        if (fraction != null) {
                            LinearProgressIndicator(
                                progress = { fraction },
                                modifier = Modifier.fillMaxWidth(),
                                color = Palette.accent,
                                trackColor = Palette.raised,
                            )
                        } else {
                            LinearProgressIndicator(
                                modifier = Modifier.fillMaxWidth(),
                                color = Palette.accent,
                                trackColor = Palette.raised,
                            )
                        }
                    }
                }

                infoMessage?.let { note ->
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(8.dp))
                            .background(ConcatColors.accentSoft)
                            .padding(10.dp),
                    ) {
                        Text(
                            text = note,
                            color = Palette.accent,
                            fontSize = 12.sp,
                            lineHeight = 17.sp,
                        )
                    }
                }

                errorMessage?.let { error ->
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(8.dp))
                            .background(ConcatColors.danger.copy(alpha = 0.16f))
                            .padding(10.dp),
                    ) {
                        Text(
                            text = error,
                            color = ConcatColors.danger,
                            fontSize = 12.sp,
                            lineHeight = 17.sp,
                        )
                    }
                }
            }
        },
        dismissButton = {
            TextButton(
                onClick = onDismiss,
                enabled = !downloading,
            ) {
                Text("Nanti", color = Palette.muted)
            }
        },
        confirmButton = {
            val readyApk = downloadedApk
            Button(
                enabled = !downloading,
                colors = ButtonDefaults.buttonColors(
                    containerColor = Palette.accent,
                    contentColor = ConcatColors.onAccent,
                ),
                onClick = {
                    if (readyApk != null && readyApk.isFile) {
                        launchInstall(readyApk)
                        return@Button
                    }
                    downloading = true
                    progress = 0f
                    errorMessage = null
                    infoMessage = null
                    scope.launch {
                        val result = AppUpdater.downloadApk(context, release) { fraction ->
                            progress = fraction
                        }
                        downloading = false
                        result.onSuccess { apk ->
                            downloadedApk = apk
                            launchInstall(apk)
                        }.onFailure { err ->
                            errorMessage = err.message ?: "Gagal mengunduh pembaruan."
                        }
                    }
                },
            ) {
                Text(
                    text = if (readyApk != null) "Pasang Sekarang" else "Update Sekarang",
                    fontWeight = FontWeight.SemiBold,
                )
            }
        },
    )
}
