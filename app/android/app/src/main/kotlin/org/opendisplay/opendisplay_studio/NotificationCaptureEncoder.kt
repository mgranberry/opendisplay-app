package org.opendisplay.opendisplay_studio

import android.app.Notification
import android.app.Person
import android.content.Context
import android.os.Build
import android.service.notification.StatusBarNotification
import java.util.zip.CRC32

/**
 * Immutable result of encoding a single Android [StatusBarNotification] (`OD-161`).
 */
internal data class CapturedNotification(
    val meta: Map<String, Any?>,
    val assets: NotificationMirrorService.NotificationAssets?,
)

/**
 * Pure notification capture encoder (`OD-161`).
 *
 * Extracts bounded metadata, structured sender identity (never treating
 * `EXTRA_TITLE` as a safe sender), visual assets via [NotificationVisualRenderer],
 * and a deterministic content fingerprint. Owns no inbox state or scheduling.
 */
internal object NotificationCaptureEncoder {
    private const val MAX_TITLE_CHARS = 256
    private const val MAX_BODY_CHARS = 1024
    private const val MAX_SUBTEXT_CHARS = 256
    private const val MAX_SENDER_CHARS = 128

    fun encodeNotification(
        appContext: Context,
        sbn: StatusBarNotification,
        renderer: NotificationVisualRenderer,
    ): CapturedNotification? {
        if (sbn.packageName == appContext.packageName) {
            return null
        }
        val notification = sbn.notification ?: return null
        if ((notification.flags and Notification.FLAG_GROUP_SUMMARY) != 0) {
            return null
        }
        if (notification.visibility == Notification.VISIBILITY_SECRET) {
            return null
        }
        val extras = notification.extras ?: return null
        val title = extras.getCharSequence(Notification.EXTRA_TITLE)
            ?.toString()?.trim()?.take(MAX_TITLE_CHARS).orEmpty()
        val text = extras.getCharSequence(Notification.EXTRA_TEXT)
            ?.toString()?.trim()?.take(MAX_BODY_CHARS).orEmpty()
        val bigText = extras.getCharSequence(Notification.EXTRA_BIG_TEXT)
            ?.toString()?.trim()?.take(MAX_BODY_CHARS).orEmpty()
        val subText = extras.getCharSequence(Notification.EXTRA_SUB_TEXT)
            ?.toString()?.trim()?.take(MAX_SUBTEXT_CHARS).orEmpty()
        val body = if (bigText.isNotEmpty()) bigText else text

        val sender = extractStructuredSender(notification)

        @Suppress("DEPRECATION")
        val expectsRemoteView =
            notification.bigContentView != null || notification.contentView != null
        val remoteViewPng = renderer.extractRemoteViewPngOnMain(notification)
        val picturePng = renderer.extractPicturePng(notification)
        val largeIconPng = renderer.extractLargeIconPng(notification)

        if (title.isEmpty() && body.isEmpty() && remoteViewPng == null && picturePng == null && !expectsRemoteView) {
            return null
        }

        val pm = appContext.packageManager
        val appLabel = try {
            val appInfo = pm.getApplicationInfo(sbn.packageName, 0)
            pm.getApplicationLabel(appInfo).toString()
        } catch (_: Exception) {
            sbn.packageName
        }

        val assets = if (remoteViewPng != null || picturePng != null || largeIconPng != null) {
            NotificationMirrorService.NotificationAssets(
                remoteViewPng = remoteViewPng,
                picturePng = picturePng,
                largeIconPng = largeIconPng,
            )
        } else {
            null
        }

        val fingerprint = computeContentFingerprint(
            sender = sender,
            title = title,
            body = body,
            subText = subText,
            remoteViewPng = remoteViewPng,
            picturePng = picturePng,
            largeIconPng = largeIconPng,
        )

        val meta = mapOf(
            "key" to sbn.key,
            "notificationId" to sbn.id,
            "channelId" to (if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) notification.channelId else null),
            "packageName" to sbn.packageName,
            "appLabel" to appLabel,
            "sender" to sender,
            "title" to title,
            "text" to body,
            "subText" to subText,
            "postTimeMs" to sbn.postTime,
            "category" to notification.category,
            "isOngoing" to sbn.isOngoing,
            "hasPicture" to (picturePng != null),
            "hasRemoteView" to (remoteViewPng != null),
            "expectsRemoteView" to expectsRemoteView,
            "hasLargeIcon" to (largeIconPng != null),
            "contentFingerprint" to fingerprint,
            "remoteViewRecaptureAttempts" to 0,
            "remoteViewRecaptureExhausted" to false,
        )
        return CapturedNotification(meta = meta, assets = assets)
    }

    /**
     * Pure JVM-testable eligibility & structured-sender normalization helper (`OD-161`):
     * rejects secret notifications and group summaries, and never promotes an
     * untrusted `title` into `sender`.
     */
    internal fun filterAndNormalizeSender(
        isSelfPackage: Boolean,
        flags: Int,
        visibility: Int,
        structuredPersonName: String?,
    ): Pair<Boolean, String?> {
        if (isSelfPackage) return false to null
        if ((flags and Notification.FLAG_GROUP_SUMMARY) != 0) return false to null
        if (visibility == Notification.VISIBILITY_SECRET) return false to null
        val sender = structuredPersonName?.trim()?.take(MAX_SENDER_CHARS)?.ifEmpty { null }
        return true to sender
    }

    internal fun extractStructuredSender(notification: Notification): String? {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.P) return null
        val extras = notification.extras ?: return null
        val person = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            extras.getParcelable(Notification.EXTRA_MESSAGING_PERSON, Person::class.java)
        } else {
            @Suppress("DEPRECATION")
            extras.getParcelable(Notification.EXTRA_MESSAGING_PERSON)
        }
        return person?.name?.toString()?.trim()?.take(MAX_SENDER_CHARS)?.ifEmpty { null }
    }

    internal fun computeContentFingerprint(
        sender: String?,
        title: String,
        body: String,
        subText: String,
        remoteViewPng: ByteArray?,
        picturePng: ByteArray?,
        largeIconPng: ByteArray?,
    ): String {
        val crc = CRC32()
        fun feed(s: String) {
            val b = s.toByteArray(Charsets.UTF_8)
            crc.update(b, 0, b.size)
            crc.update(0)
        }
        feed(sender.orEmpty())
        feed(title)
        feed(body)
        feed(subText)
        if (remoteViewPng != null) {
            crc.update(remoteViewPng, 0, remoteViewPng.size)
        }
        if (picturePng != null) {
            crc.update(picturePng, 0, picturePng.size)
        }
        if (largeIconPng != null) {
            crc.update(largeIconPng, 0, largeIconPng.size)
        }
        return "${remoteViewPng?.size ?: 0}:${picturePng?.size ?: 0}:${largeIconPng?.size ?: 0}:${crc.value.toString(16)}"
    }
}
