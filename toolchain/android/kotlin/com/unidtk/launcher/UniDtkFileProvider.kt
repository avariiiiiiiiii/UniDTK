package com.unidtk.launcher

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap
import java.io.File
import java.io.IOException

/**
 * Read-only provider that lets other applications open a file the desk hands to them, without
 * exporting a single directory.
 *
 * The URI carries the absolute path (`content://com.unidtk.launcher.fileprovider/f/storage/...`),
 * and [openFile] resolves it back through [File.getCanonicalFile] and refuses anything that does not
 * live under `/storage/emulated/0`, this application's `filesDir` or its `cacheDir` - so `../` sequences,
 * symlinks and `content://` guesses cannot escape the allowed roots. Write modes are refused entirely.
 *
 * [query] answers the `OpenableColumns` row Android's package installer asks for on `content://`
 * APK URIs before it shows the install confirmation.
 */
class UniDtkFileProvider : ContentProvider() {

    override fun onCreate(): Boolean = true

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor? {
        if (mode != MODE_READ) return null
        val file = resolve(uri) ?: return null
        return try {
            ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
        } catch (_: IOException) {
            null
        } catch (_: SecurityException) {
            null
        } catch (_: Throwable) {
            null
        }
    }

    override fun getType(uri: Uri): String? = resolve(uri)?.let { mimeTypeFor(it) }

    @Suppress("UNUSED_PARAMETER")
    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor? {
        val file = resolve(uri) ?: return null
        // Android's PackageInstaller queries these columns on content:// APK URIs before it
        // will show the install confirmation dialog.
        val columns: Array<String> = if (projection == null) {
            arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
        } else {
            arrayOf(*projection)
        }
        val cursor = MatrixCursor(columns)
        val row = ArrayList<Any?>(columns.size)
        for (column in columns) {
            row.add(
                when (column) {
                    OpenableColumns.DISPLAY_NAME -> file.name
                    OpenableColumns.SIZE -> file.length()
                    else -> null
                },
            )
        }
        cursor.addRow(row)
        return cursor
    }

    @Suppress("UNUSED_PARAMETER")
    override fun insert(uri: Uri, values: ContentValues?): Uri? = null

    @Suppress("UNUSED_PARAMETER")
    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0

    @Suppress("UNUSED_PARAMETER")
    override fun update(
        uri: Uri,
        values: ContentValues?,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int = 0

    private fun resolve(uri: Uri): File? {
        val context = context ?: return null
        if (uri.scheme != SCHEME || uri.authority != AUTHORITY) return null
        val segments = uri.pathSegments
        if (segments.size < 2 || segments[0] != PREFIX) return null
        val path = "/" + segments.drop(1).joinToString("/")
        val file = try {
            File(path).canonicalFile
        } catch (_: IOException) {
            return null
        } catch (_: Throwable) {
            return null
        }
        if (!file.isFile) return null
        return if (isUnderAllowedRoot(file, context)) file else null
    }

    private fun isUnderAllowedRoot(file: File, context: Context): Boolean {
        val target = file.path
        val roots = arrayOf(SHARED_ROOT, filesRoot(context), cacheRoot(context))
        for (root in roots) {
            if (root.isEmpty()) continue
            if (target == root) return true
            if (target.startsWith("$root/")) return true
        }
        return false
    }

    companion object {
        const val AUTHORITY: String = "com.unidtk.launcher.fileprovider"

        private const val SCHEME = "content"
        private const val PREFIX = "f"
        private const val MODE_READ = "r"
        private const val SHARED_ROOT = "/storage/emulated/0"
        private const val FALLBACK_MIME = "application/octet-stream"
        private const val MIME_APK = "application/vnd.android.package-archive"

        /** Builds the provider URI for an absolute path. */
        @JvmStatic
        fun uriFor(path: String): Uri {
            return Uri.parse("$SCHEME://$AUTHORITY/$PREFIX" + Uri.encode(path, "/"))
        }

        /** Best-effort MIME type from the file extension. */
        @JvmStatic
        fun mimeTypeFor(file: File): String {
            val extension = file.extension.lowercase()
            if (extension.isEmpty()) return FALLBACK_MIME
            // The system package installer refuses a content:// APK whose MIME type is not the
            // package-archive one, and MimeTypeMap does not always know "apk".
            if (extension == "apk") return MIME_APK
            val resolved = try {
                MimeTypeMap.getSingleton().getMimeTypeFromExtension(extension)
            } catch (_: Throwable) {
                null
            }
            return resolved ?: FALLBACK_MIME
        }

        private fun filesRoot(context: Context): String {
            return try {
                context.filesDir?.canonicalPath.orEmpty()
            } catch (_: IOException) {
                ""
            } catch (_: Throwable) {
                ""
            }
        }

        private fun cacheRoot(context: Context): String {
            return try {
                context.cacheDir?.canonicalPath.orEmpty()
            } catch (_: IOException) {
                ""
            } catch (_: Throwable) {
                ""
            }
        }
    }
}
