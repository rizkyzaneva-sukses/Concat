// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Rizky Zaneva

package app.concat.editor.update

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.core.content.FileProvider
import app.concat.editor.BuildConfig
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject

/**
 * In-app auto-updater for Android: checks GitHub Releases (or a configured team
 * update server), verifies the APK's SHA-256 digest from `manifest.json`, and
 * hands the verified APK to Android's package installer via [FileProvider].
 */
object AppUpdater {
    const val DEFAULT_REPO = "rizkyzaneva-sukses/Concat"
    private const val PREFS_NAME = "concat_team_prefs"
    private const val KEY_SERVER_URL = "custom_update_server_url"
    private const val CONNECT_TIMEOUT_MS = 15_000
    private const val READ_TIMEOUT_MS = 30_000
    private const val MAX_REDIRECTS = 5

    /** One release ready to download and install on Android. */
    data class UpdateRelease(
        val version: String,
        val tag: String,
        val publishedAt: String,
        val notes: String,
        val apkUrl: String,
        val sha256: String,
        val sizeBytes: Long,
    )

    /** Outcome of checking for a newer version. */
    sealed class CheckResult {
        data class Available(val release: UpdateRelease) : CheckResult()
        data object UpToDate : CheckResult()
        data class Error(val message: String) : CheckResult()
    }

    /** Outcome of launching the Android package installer for a downloaded APK. */
    sealed class InstallOutcome {
        data object Launched : InstallOutcome()
        data object NeedsUnknownSourcesPermission : InstallOutcome()
        data class Error(val message: String) : InstallOutcome()
    }

    private data class SemVer(val major: Int, val minor: Int, val patch: Int) : Comparable<SemVer> {
        override fun compareTo(other: SemVer): Int {
            if (major != other.major) return major.compareTo(other.major)
            if (minor != other.minor) return minor.compareTo(other.minor)
            return patch.compareTo(other.patch)
        }

        override fun toString(): String = "$major.$minor.$patch"

        companion object {
            fun parse(raw: String, allowSuffix: Boolean = false): SemVer? {
                val trimmed = raw.trim().removePrefix("v")
                val core = if (allowSuffix) trimmed.substringBefore('-') else trimmed
                val parts = core.split('.')
                if (parts.size != 3) return null
                val major = parts[0].toIntOrNull()?.takeIf { it >= 0 } ?: return null
                val minor = parts[1].toIntOrNull()?.takeIf { it >= 0 } ?: return null
                val patch = parts[2].toIntOrNull()?.takeIf { it >= 0 } ?: return null
                return SemVer(major, minor, patch)
            }
        }
    }

    private data class ReleaseCandidate(
        val version: SemVer,
        val tag: String,
        val publishedAt: String,
        val notes: String,
    )

    /** Returns the saved custom update server base URL, or empty when using GitHub Releases. */
    fun getServerUrl(context: Context): String {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        return normalizeServerUrl(prefs.getString(KEY_SERVER_URL, null)) ?: ""
    }

    /** Persists an optional custom update server base URL; blank resets to GitHub Releases. */
    fun setServerUrl(context: Context, url: String?) {
        val normalized = normalizeServerUrl(url)
        val editor = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit()
        if (normalized == null) {
            editor.remove(KEY_SERVER_URL)
        } else {
            editor.putString(KEY_SERVER_URL, normalized)
        }
        editor.apply()
    }

    private fun normalizeServerUrl(raw: String?): String? {
        val trimmed = raw?.trim()?.trimEnd('/') ?: return null
        return trimmed.takeIf { it.isNotEmpty() }
    }

    private fun releasesUrl(customBase: String?): String =
        if (customBase != null) {
            "$customBase/releases.json"
        } else {
            "https://api.github.com/repos/$DEFAULT_REPO/releases?per_page=100"
        }

    private fun manifestUrl(customBase: String?, tag: String): String =
        if (customBase != null) {
            "$customBase/$tag/manifest.json"
        } else {
            "https://github.com/$DEFAULT_REPO/releases/download/$tag/manifest.json"
        }

    /** Checks for a newer release and fetches its `manifest.json` APK metadata. */
    suspend fun checkForUpdate(context: Context): CheckResult = withContext(Dispatchers.IO) {
        try {
            val current = SemVer.parse(BuildConfig.VERSION_NAME, allowSuffix = true)
                ?: return@withContext CheckResult.Error("Versi aplikasi saat ini tidak valid: ${BuildConfig.VERSION_NAME}")
            val customBase = normalizeServerUrl(getServerUrl(context))
            val releasesText = fetchText(releasesUrl(customBase))
            val latest = parseLatestRelease(releasesText, current)
                ?: return@withContext CheckResult.UpToDate

            val manifestText = fetchText(manifestUrl(customBase, latest.tag))
            val manifest = JSONObject(manifestText)
            val apkEntry = manifest
                .optJSONObject("binaries")
                ?.optJSONObject("android")
                ?.optJSONObject("arm64")
                ?.optJSONObject("apk")
                ?: return@withContext CheckResult.Error(
                    "Paket APK Android (arm64) belum tersedia untuk rilis ${latest.tag}.",
                )

            val apkUrl = apkEntry.optString("url", "").trim()
            val sha256 = apkEntry.optString("sha256", "").trim().lowercase()
            val sizeBytes = apkEntry.optLong("bytes", 0L)
            if (apkUrl.isEmpty() || sha256.length != 64) {
                return@withContext CheckResult.Error(
                    "Manifest rilis ${latest.tag} tidak memiliki URL atau checksum SHA-256 APK yang valid.",
                )
            }

            CheckResult.Available(
                UpdateRelease(
                    version = latest.version.toString(),
                    tag = latest.tag,
                    publishedAt = latest.publishedAt,
                    notes = latest.notes,
                    apkUrl = apkUrl,
                    sha256 = sha256,
                    sizeBytes = sizeBytes,
                ),
            )
        } catch (e: Exception) {
            CheckResult.Error(e.message ?: "Gagal memeriksa pembaruan.")
        }
    }

    private fun parseLatestRelease(jsonText: String, current: SemVer): ReleaseCandidate? {
        val trimmed = jsonText.trim()
        if (trimmed.startsWith("{")) {
            val obj = JSONObject(trimmed)
            val message = obj.optString("message", "").trim()
            if (message.isNotEmpty()) {
                throw IOException("Server pembaruan menjawab: $message")
            }
            throw IOException("Format daftar rilis tidak dikenali.")
        }
        val array = JSONArray(trimmed)
        var best: ReleaseCandidate? = null
        for (i in 0 until array.length()) {
            val entry = array.optJSONObject(i) ?: continue
            if (entry.optBoolean("draft", false) || entry.optBoolean("prerelease", false)) {
                continue
            }
            val tag = entry.optString("tag_name", "").trim()
            val version = SemVer.parse(tag) ?: continue
            if (version <= current) continue
            if (best == null || version > best.version) {
                val published = entry.optString("published_at", "").take(10)
                val notes = if (entry.isNull("body")) "" else entry.optString("body", "").trim()
                best = ReleaseCandidate(
                    version = version,
                    tag = tag,
                    publishedAt = published,
                    notes = notes,
                )
            }
        }
        return best
    }

    /**
     * Downloads the release APK into `cacheDir/updates/Concat-<version>.apk`,
     * streaming progress as `0f..1f` (or `null` if size is unknown), and verifies
     * its SHA-256 digest before returning the file.
     */
    suspend fun downloadApk(
        context: Context,
        release: UpdateRelease,
        onProgress: (Float?) -> Unit,
    ): Result<File> = withContext(Dispatchers.IO) {
        val updatesDir = File(context.cacheDir, "updates")
        if (!updatesDir.exists() && !updatesDir.mkdirs()) {
            return@withContext Result.failure(IOException("Tidak bisa membuat folder unduhan pembaruan."))
        }
        val targetFile = File(updatesDir, "Concat-${release.version}.apk")
        val partialFile = File(updatesDir, "Concat-${release.version}.apk.part")

        // Remove stale APK files from previous update attempts.
        updatesDir.listFiles()?.forEach { existing ->
            if (existing != targetFile) {
                existing.delete()
            }
        }

        // Reuse an already-downloaded APK if its SHA-256 already matches.
        if (targetFile.isFile && sha256Of(targetFile).equals(release.sha256, ignoreCase = true)) {
            onProgress(1f)
            return@withContext Result.success(targetFile)
        }

        var connection: HttpURLConnection? = null
        try {
            connection = openFollowingRedirects(release.apkUrl)
            val status = connection.responseCode
            if (status !in 200..299) {
                return@withContext Result.failure(IOException("Gagal mengunduh APK (HTTP $status)."))
            }
            val contentLength = connection.contentLengthLong.takeIf { it > 0L } ?: release.sizeBytes
            val digest = MessageDigest.getInstance("SHA-256")
            var downloaded = 0L
            var lastReported = -1L

            onProgress(if (contentLength > 0L) 0f else null)
            connection.inputStream.use { input ->
                FileOutputStream(partialFile).use { output ->
                    val buffer = ByteArray(64 * 1024)
                    while (true) {
                        coroutineContext.ensureActive()
                        val read = input.read(buffer)
                        if (read <= 0) break
                        output.write(buffer, 0, read)
                        digest.update(buffer, 0, read)
                        downloaded += read
                        if (contentLength > 0L && downloaded - lastReported >= 128 * 1024) {
                            lastReported = downloaded
                            onProgress((downloaded.toFloat() / contentLength.toFloat()).coerceIn(0f, 1f))
                        }
                    }
                    output.flush()
                }
            }

            val actualHash = bytesToHex(digest.digest())
            if (!actualHash.equals(release.sha256, ignoreCase = true)) {
                partialFile.delete()
                return@withContext Result.failure(
                    IOException("Verifikasi SHA-256 gagal: file unduhan korup atau tidak cocok."),
                )
            }

            if (targetFile.exists()) {
                targetFile.delete()
            }
            if (!partialFile.renameTo(targetFile)) {
                partialFile.delete()
                return@withContext Result.failure(IOException("Gagal menyimpan file APK yang sudah diunduh."))
            }
            onProgress(1f)
            Result.success(targetFile)
        } catch (e: CancellationException) {
            partialFile.delete()
            throw e
        } catch (e: Exception) {
            partialFile.delete()
            Result.failure(e)
        } finally {
            connection?.disconnect()
        }
    }

    /**
     * Checks Android 8+ install permission and starts the system package
     * installer for [apkFile] using [FileProvider].
     */
    fun installApk(context: Context, apkFile: File): InstallOutcome {
        if (!apkFile.isFile) {
            return InstallOutcome.Error("File APK tidak ditemukan.")
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            !context.packageManager.canRequestPackageInstalls()
        ) {
            return try {
                val intent = Intent(
                    Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                    Uri.parse("package:${context.packageName}"),
                ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                context.startActivity(intent)
                InstallOutcome.NeedsUnknownSourcesPermission
            } catch (e: Exception) {
                InstallOutcome.Error(e.message ?: "Tidak dapat membuka pengaturan izin pemasangan aplikasi.")
            }
        }
        return try {
            val uri = FileProvider.getUriForFile(context, "${context.packageName}.files", apkFile)
            val intent = Intent(Intent.ACTION_VIEW)
                .setDataAndType(uri, "application/vnd.android.package-archive")
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
            context.startActivity(intent)
            InstallOutcome.Launched
        } catch (e: Exception) {
            InstallOutcome.Error(e.message ?: "Tidak dapat membuka pemasang APK Android.")
        }
    }

    private fun fetchText(url: String): String {
        val connection = openFollowingRedirects(url, accept = "application/vnd.github+json")
        try {
            val status = connection.responseCode
            val stream = if (status in 200..299) connection.inputStream else connection.errorStream
            val body = stream?.bufferedReader(Charsets.UTF_8)?.use { it.readText() } ?: ""
            if (status !in 200..299) {
                val detail = try {
                    JSONObject(body).optString("message", "").ifBlank { body.take(160) }
                } catch (_: Exception) {
                    body.take(160)
                }
                throw IOException("Server menjawab HTTP $status${if (detail.isNotBlank()) ": $detail" else ""}")
            }
            return body
        } finally {
            connection.disconnect()
        }
    }

    private fun openFollowingRedirects(
        initialUrl: String,
        accept: String? = null,
    ): HttpURLConnection {
        var currentUrl = initialUrl
        repeat(MAX_REDIRECTS + 1) {
            val conn = (URL(currentUrl).openConnection() as HttpURLConnection).apply {
                requestMethod = "GET"
                connectTimeout = CONNECT_TIMEOUT_MS
                readTimeout = READ_TIMEOUT_MS
                instanceFollowRedirects = false
                setRequestProperty("User-Agent", "Concat/${BuildConfig.VERSION_NAME}")
                if (accept != null) {
                    setRequestProperty("Accept", accept)
                }
            }
            val code = conn.responseCode
            if (code in setOf(301, 302, 303, 307, 308)) {
                val location = conn.getHeaderField("Location")
                conn.disconnect()
                if (location.isNullOrBlank()) {
                    throw IOException("Server melakukan redirect tanpa tujuan (HTTP $code).")
                }
                currentUrl = URL(URL(currentUrl), location).toString()
            } else {
                return conn
            }
        }
        throw IOException("Terlalu banyak redirect saat menghubungi server pembaruan.")
    }

    private fun sha256Of(file: File): String {
        val digest = MessageDigest.getInstance("SHA-256")
        file.inputStream().use { input ->
            val buffer = ByteArray(64 * 1024)
            while (true) {
                val read = input.read(buffer)
                if (read <= 0) break
                digest.update(buffer, 0, read)
            }
        }
        return bytesToHex(digest.digest())
    }

    private fun bytesToHex(bytes: ByteArray): String =
        bytes.joinToString(separator = "") { byte -> "%02x".format(byte) }
}
