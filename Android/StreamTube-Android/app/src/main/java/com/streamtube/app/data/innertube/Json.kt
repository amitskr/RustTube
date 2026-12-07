package com.streamtube.app.data.innertube

import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.doubleOrNull
import kotlinx.serialization.json.longOrNull

/** Small helpers for digging through Innertube JSON (a port of the desktop app's json.rs). */
internal object J {
    operator fun JsonElement?.get(key: String): JsonElement? = (this as? JsonObject)?.get(key)

    /** A JSON pointer: "/a/b/0/c". */
    fun at(v: JsonElement?, path: String): JsonElement? {
        var cur = v
        for (part in path.split('/')) {
            if (part.isEmpty()) continue
            cur = when (cur) {
                is JsonObject -> cur[part]
                is JsonArray -> part.toIntOrNull()?.let { cur.getOrNull(it) }
                else -> return null
            }
        }
        return cur
    }

    fun str(v: JsonElement?): String? = (v as? JsonPrimitive)?.takeIf { it.isString }?.content
    fun s(v: JsonElement?, path: String): String? = str(at(v, path))
    fun long(v: JsonElement?): Long? = (v as? JsonPrimitive)?.let { it.longOrNull ?: it.content.toLongOrNull() }
    fun double(v: JsonElement?): Double? = (v as? JsonPrimitive)?.doubleOrNull
    fun bool(v: JsonElement?): Boolean? = (v as? JsonPrimitive)?.booleanOrNull
    fun arr(v: JsonElement?): List<JsonElement> = (v as? JsonArray) ?: emptyList()

    /** Text from {simpleText}, {runs:[{text}]}, {content} or a plain string. */
    fun text(v: JsonElement?): String {
        if (v == null || v is JsonNull) return ""
        str(v)?.let { return it }
        str(v["simpleText"])?.let { return it }
        (v["runs"] as? JsonArray)?.let { runs -> return runs.joinToString("") { str(it["text"]).orEmpty() } }
        str(v["content"])?.let { return it }
        return ""
    }

    fun optText(v: JsonElement?): String? = text(v).takeIf { it.isNotEmpty() }

    /** Depth-first search for the first value under [key]. */
    fun find(v: JsonElement?, key: String): JsonElement? = when (v) {
        is JsonObject -> v[key] ?: v.values.firstNotNullOfOrNull { find(it, key) }
        is JsonArray -> v.firstNotNullOfOrNull { find(it, key) }
        else -> null
    }

    /** Every value under [key], not looking inside a match. */
    fun findAll(v: JsonElement?, key: String, out: MutableList<JsonElement> = ArrayList()): MutableList<JsonElement> {
        when (v) {
            is JsonObject -> for ((k, c) in v) if (k == key) out.add(c) else findAll(c, key, out)
            is JsonArray -> v.forEach { findAll(it, key, out) }
            else -> Unit
        }
        return out
    }

    /** Renderers that only ever hold ads or paid promotions. */
    val AD_RENDERERS = setOf(
        "adSlotRenderer", "inFeedAdLayoutRenderer", "adSlotAndLayoutMetadata", "promotedVideoRenderer",
        "compactPromotedVideoRenderer", "promotedSparklesWebRenderer", "promotedSparklesTextSearchRenderer",
        "searchPyvRenderer", "bannerPromoRenderer", "statementBannerRenderer", "brandVideoShelfRenderer",
        "brandVideoSingletonRenderer", "videoMastheadAdV3Renderer", "mastheadAdV4Renderer", "primetimePromoRenderer",
        "playerLegacyDesktopWatchAdsRenderer", "adBreakServiceRenderer", "displayAdRenderer",
        "actionCompanionAdRenderer", "feedAdMetadataViewModel",
    )
    private val AD_MARKERS = setOf("adSlotLoggingData", "adLayoutLoggingData", "adClientParams", "adVideoId", "promotedVideoRenderer")

    fun isAd(v: JsonElement?): Boolean = when (v) {
        is JsonObject -> v.any { (k, c) ->
            k in AD_MARKERS || k in AD_RENDERERS ||
                ((k == "style" || k == "badgeStyle") && str(c).let { it == "BADGE_STYLE_TYPE_AD" || it == "BADGE_STYLE_TYPE_AD_INFO" }) ||
                (k == "iconType" && str(c) == "AD_BADGE") || isAd(c)
        }
        is JsonArray -> v.any { isAd(it) }
        else -> false
    }

    private fun thumbs(v: JsonElement?): List<JsonElement> = arr(v["thumbnails"] ?: v["sources"])

    /** The smallest thumbnail that still fills a phone-wide card, else the largest. */
    fun bestThumb(v: JsonElement?): String? {
        val list = thumbs(v)
        if (list.isEmpty()) return null
        fun w(t: JsonElement) = long(t["width"]) ?: 0
        fun h(t: JsonElement) = long(t["height"]) ?: 0
        val best = list.filter { w(it) >= 600 || h(it) >= 700 }.minByOrNull { w(it) * maxOf(h(it), 1) }
            ?: list.maxByOrNull { w(it) }
        return str(best["url"])?.let(::fixUrl)?.let(::limitAvatar)
    }

    fun smallThumb(v: JsonElement?): String? = str(thumbs(v).firstOrNull()["url"])?.let(::fixUrl)

    /** Avatars come as 900 px; ask for 240 px. */
    fun limitAvatar(u: String): String {
        if (!(u.contains("yt3.ggpht.com") || u.contains("yt3.googleusercontent.com"))) return u
        val i = u.lastIndexOf("=s")
        if (i < 0) return u
        val rest = u.substring(i + 2)
        val digits = rest.takeWhile { it.isDigit() }
        val n = digits.toIntOrNull() ?: return u
        return if (n > 240) u.substring(0, i) + "=s240" + rest.substring(digits.length) else u
    }

    fun fixUrl(u: String): String = if (u.startsWith("//")) "https:$u" else u

    /** "1:02:03" -> 3723. */
    fun parseDuration(s: String?): Long? {
        val t = s?.trim().orEmpty()
        if (t.isEmpty()) return null
        var total = 0L
        for (p in t.split(':')) total = total * 60 + (p.trim().toLongOrNull() ?: return null)
        return total
    }

    /** "1.2M views", "12,345 views", "3.4K" -> an approximate count, or -1. */
    fun parseCount(s: String?): Long {
        val t = s?.trim()?.lowercase() ?: return -1
        if (t.startsWith("no ")) return 0
        val m = Regex("""([\d.,]+)\s*([kmb])?""").find(t) ?: return -1
        val raw = m.groupValues[1]
        val suffix = m.groupValues[2]
        val num = if (suffix.isEmpty()) raw.replace(",", "").replace(".", "").toDoubleOrNull() else raw.replace(",", ".").toDoubleOrNull()
        num ?: return -1
        return (num * when (suffix) { "k" -> 1e3; "m" -> 1e6; "b" -> 1e9; else -> 1.0 }).toLong()
    }

    /** "3 days ago" / "Streamed 2 weeks ago" -> an approximate epoch time in ms. */
    fun parseRelativeTime(s: String?, now: Long = System.currentTimeMillis()): Long? {
        val t = s?.lowercase() ?: return null
        val m = Regex("""(\d+)\s*(second|sec|minute|min|hour|hr|day|week|month|year)s?""").find(t) ?: return null
        val n = m.groupValues[1].toLong()
        val unit = when (m.groupValues[2]) {
            "second", "sec" -> 1_000L
            "minute", "min" -> 60_000L
            "hour", "hr" -> 3_600_000L
            "day" -> 86_400_000L
            "week" -> 7 * 86_400_000L
            "month" -> 30 * 86_400_000L
            else -> 365 * 86_400_000L
        }
        return now - n * unit
    }
}
