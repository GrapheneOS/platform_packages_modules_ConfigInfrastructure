package android.provider;

import android.annotation.Nullable;
import android.ext.AppInfoExt;
import android.ext.PackageId;
import android.os.Environment;
import android.os.StrictMode;
import android.util.ArrayMap;
import android.util.Log;

import org.json.JSONException;
import org.json.JSONObject;

import java.io.IOException;
import java.nio.file.DirectoryIteratorException;
import java.nio.file.Files;
import java.nio.file.NoSuchFileException;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.Collections;
import java.util.Map;

/** Image-backed DeviceConfig for apps selected to use their own defaults for missing flags. */
final class LocalDeviceConfig {
    private static final String TAG = "LocalDeviceConfig";
    private static final String SNAPSHOT_SUFFIX = ".json";
    @Nullable private static volatile Map<String, Map<String, String>> sNamespaces;

    private LocalDeviceConfig() {}

    /** Returns null for an unselected process. A selected app may have no snapshots. */
    @Nullable
    private static Map<String, Map<String, String>> getNamespaces() {
        var cached = sNamespaces;
        if (cached != null) return cached;
        // The package ID is unknown until app bind, so do not cache a miss.
        String pkg = getPackageName(AppInfoExt.getInitialPackageId());
        if (pkg == null) return null;
        synchronized (LocalDeviceConfig.class) {
            if (sNamespaces == null) {
                sNamespaces = loadNamespaces(pkg);
            }
            return sNamespaces;
        }
    }

    /** Returns the package whose snapshots a process with this package ID reads, if any. */
    @Nullable
    private static String getPackageName(int packageId) {
        return switch (packageId) {
            case PackageId.PIXEL_HEALTH -> PackageId.PIXEL_HEALTH_NAME;
            default -> null;
        };
    }

    private static Map<String, Map<String, String>> loadNamespaces(String pkg) {
        Path dir = Environment.getSystemExtDirectory().toPath()
                .resolve("etc/local-deviceconfig").resolve(pkg);
        var result = new ArrayMap<String, Map<String, String>>();
        var previous = StrictMode.allowThreadDiskReads();
        try (var files = Files.newDirectoryStream(dir, "*" + SNAPSHOT_SUFFIX)) {
            for (Path file : files) {
                String name = file.getFileName().toString();
                String namespace = name.substring(0, name.length() - SNAPSHOT_SUFFIX.length());
                result.put(namespace, readFlags(file));
            }
        } catch (NoSuchFileException e) {
            // This package has no local namespaces.
        } catch (IOException | DirectoryIteratorException e) {
            Log.e(TAG, "Unable to list " + dir, e);
        } finally {
            StrictMode.setThreadPolicy(previous);
        }
        return result;
    }

    private static Map<String, String> readFlags(Path file) {
        try {
            JSONObject json = new JSONObject(Files.readString(file));
            var values = new ArrayMap<String, String>(json.length());
            for (String key : json.keySet()) {
                values.put(key, json.getString(key));
            }
            if (Log.isLoggable(TAG, Log.VERBOSE)) {
                Log.v(TAG, "Loaded " + values.size() + " flags from " + file);
            }
            return values;
        } catch (NoSuchFileException e) {
            if (Log.isLoggable(TAG, Log.VERBOSE)) {
                Log.v(TAG, "No snapshot at " + file + ", using app defaults");
            }
        } catch (IOException | JSONException e) {
            Log.e(TAG, "Unable to read " + file, e);
        }
        return Collections.emptyMap();
    }

    @Nullable
    static DeviceConfig.Properties getProperties(String namespace, String[] names) {
        var namespaces = getNamespaces();
        if (namespaces == null) {
            return null;
        }
        Map<String, String> values = namespaces.getOrDefault(namespace, Collections.emptyMap());
        if (names.length != 0) {
            var selected = new ArrayMap<String, String>();
            for (String name : names) {
                String value = values.get(name);
                if (value != null) {
                    selected.put(name, value);
                }
            }
            values = selected;
        }
        if (Log.isLoggable(TAG, Log.VERBOSE)) {
            Log.v(TAG, "Read " + namespace + " keys=" + Arrays.toString(names) + " values=" + values);
        }
        return new DeviceConfig.Properties(namespace, values);
    }
}
