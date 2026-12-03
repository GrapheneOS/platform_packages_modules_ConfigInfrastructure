package com.android.server.deviceconfig;

import android.annotation.Nullable;
import android.os.Environment;
import android.provider.DeviceConfig;
import android.provider.DeviceConfigDataStore;
import android.provider.SettingsConfigDataStore;
import android.util.Log;
import android.util.Slog;

import com.google.common.hash.Hashing;

import org.json.JSONException;
import org.json.JSONObject;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.Base64;
import java.util.HashMap;
import java.util.Map;
import java.util.Objects;

/** Installs image defaults in the system DeviceConfig store after its observers are registered. */
final class GlobalDeviceConfig {
    private static final String TAG = "GlobalDeviceConfig";

    /**
     * Tracks image defaults across boots by {@code namespace:key}. A committed entry holds one
     * value ID. A pending write holds {@code oldId newId}, separated by one space. Each ID is the
     * Base64-encoded SHA-256 digest of the UTF-8 flag value, or {@code -} for an absent flag.
     * A missing entry means the image has no ownership claim.
     */
    private static final String PREVIOUS = "global_deviceconfig_image_defaults";

    static final class Summary {
        int installed;
        int updated;
        int removed;
        int preserved;
        int unchanged;
    }

    static void apply() {
        Path dir = Environment.getSystemExtDirectory().toPath().resolve("etc/global-deviceconfig");
        try {
            Summary summary = apply(dir, new SettingsConfigDataStore());
            if (Log.isLoggable(TAG, Log.DEBUG)) {
                Slog.d(TAG, "Image defaults installed=" + summary.installed
                        + " updated=" + summary.updated + " removed=" + summary.removed
                        + " preserved=" + summary.preserved + " unchanged=" + summary.unchanged);
            }
        } catch (IOException | JSONException | RuntimeException e) {
            // These defaults are optional. A failure here must not stop system_server from booting.
            Slog.e(TAG, "Unable to apply DeviceConfig defaults from " + dir, e);
        }
    }

    static Summary apply(Path dir, DeviceConfigDataStore store) throws IOException, JSONException {
        // Read the complete image first. An unreadable snapshot is not a request to remove flags.
        var defaults = readDefaults(dir);
        DeviceConfig.Properties previous = store.getProperties(PREVIOUS);
        // A previously tracked key missing from the image has a desired value of null (removal).
        for (String name : previous.getKeyset()) {
            int colon = name.indexOf(':');
            if (colon > 0) {
                String namespace = name.substring(0, colon);
                String key = name.substring(colon + 1);
                defaults.computeIfAbsent(namespace, k -> new HashMap<>()).putIfAbsent(key, null);
            }
        }
        Summary summary = new Summary();
        for (var entry : defaults.entrySet()) {
            // Compare stored values, independently of sticky shell overrides.
            DeviceConfig.Properties current = store.getProperties(entry.getKey());
            for (var flag : entry.getValue().entrySet()) {
                reconcile(store, previous, current, flag.getKey(), flag.getValue(), summary);
            }
        }
        return summary;
    }

    private static void reconcile(DeviceConfigDataStore store, DeviceConfig.Properties previous,
            DeviceConfig.Properties properties, String key, @Nullable String desired, Summary summary)
            throws IOException {
        String namespace = properties.getNamespace();
        String current = properties.getString(key, null);
        String name = namespace + ":" + key;
        String previousState = previous.getString(name, null);
        String currentId = valueId(current);
        // The image can claim an unset key. For a key it already owns, the value must match
        // the committed ID or either ID recorded for an interrupted write.
        boolean canApply;
        if (previousState == null) {
            canApply = current == null;
        } else {
            var recordedIds = Arrays.asList(previousState.split(" ", 2));
            canApply = recordedIds.contains(currentId);
        }
        if (!canApply) {
            if (previousState != null && desired == null) {
                write(store, PREVIOUS, name, null);
            }
            summary.preserved++;
            return;
        }
        String desiredId = valueId(desired);
        String committed = desired == null ? null : desiredId;
        if (Objects.equals(current, desired)) {
            // The flag write may have succeeded just before an interrupted boot.
            if (!Objects.equals(previousState, committed)) {
                write(store, PREVIOUS, name, committed);
            }
            summary.unchanged++;
            return;
        }

        // Until the flag write is committed, either value may be ours on the next boot.
        String pending = currentId + " " + desiredId;
        if (!pending.equals(previousState)) {
            write(store, PREVIOUS, name, pending);
        }
        write(store, namespace, key, desired);
        write(store, PREVIOUS, name, committed);
        if (desired == null) {
            summary.removed++;
        } else if (current == null) {
            summary.installed++;
        } else {
            summary.updated++;
        }
    }

    // A transition must fit in a single setting even when both flag values are at its size limit.
    private static String valueId(@Nullable String value) {
        if (value == null) {
            return "-";
        }
        byte[] hash = Hashing.sha256().hashString(value, StandardCharsets.UTF_8).asBytes();
        return Base64.getEncoder().encodeToString(hash);
    }

    private static Map<String, Map<String, String>> readDefaults(Path dir)
            throws IOException, JSONException {
        Map<String, Map<String, String>> defaults = new HashMap<>();
        if (Files.notExists(dir)) return defaults;
        try (var files = Files.newDirectoryStream(dir, "*.json")) {
            for (Path file : files) {
                String name = file.getFileName().toString();
                String namespace = name.substring(0, name.length() - ".json".length());
                if (namespace.equals(PREVIOUS) || namespace.contains(":") || namespace.isEmpty()) {
                    throw new IOException("Invalid DeviceConfig namespace in " + file);
                }
                JSONObject json = new JSONObject(Files.readString(file));
                Map<String, String> values = new HashMap<>();
                for (String key : json.keySet()) {
                    values.put(key, json.getString(key));
                }
                defaults.put(namespace, values);
            }
        }
        return defaults;
    }

    private static void write(DeviceConfigDataStore store, String namespace, String key,
            @Nullable String value) throws IOException {
        boolean success = value == null ? store.deleteProperty(namespace, key)
                : store.setProperty(namespace, key, value, true);
        if (!success) {
            throw new IOException("Unable to update DeviceConfig " + namespace + "/" + key);
        }
    }
}
