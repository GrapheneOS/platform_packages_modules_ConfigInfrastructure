package com.android.server.deviceconfig;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertThrows;

import android.provider.DeviceConfig;
import android.provider.SettingsConfigDataStore;

import org.json.JSONException;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashMap;
import java.util.Map;

public class GlobalDeviceConfigTest {
    @Rule public final TemporaryFolder folder = new TemporaryFolder();

    private static class Store extends SettingsConfigDataStore {
        final Map<String, Map<String, String>> values = new HashMap<>();
        int writes;
        int failWrite;

        @Override
        public DeviceConfig.Properties getProperties(String namespace, String... names) {
            var result = new DeviceConfig.Properties.Builder(namespace);
            values.getOrDefault(namespace, Map.of()).forEach(result::setString);
            return result.build();
        }

        @Override
        public boolean setProperty(String namespace, String key, String value, boolean makeDefault) {
            if (++writes == failWrite) {
                return false;
            }
            values.computeIfAbsent(namespace, k -> new HashMap<>()).put(key, value);
            return true;
        }

        @Override
        public boolean deleteProperty(String namespace, String key) {
            if (++writes == failWrite) {
                return false;
            }
            values.get(namespace).remove(key);
            return true;
        }
    }

    @Test
    public void updatesAndRemovesOnlyImageValues() throws Exception {
        Path dir = folder.newFolder().toPath();
        Path file = dir.resolve("display_manager.json");
        Store store = new Store();
        store.setProperty("display_manager", "existing", "same", false);
        Files.writeString(file, """
                {
                  "owned": "first",
                  "modified": "first",
                  "existing": "same"
                }
                """);
        var firstBoot = GlobalDeviceConfig.apply(dir, store);
        assertEquals(2, firstBoot.installed);
        assertEquals(1, firstBoot.preserved);
        int writes = store.writes;
        var nextBoot = GlobalDeviceConfig.apply(dir, store);
        assertEquals(writes, store.writes);
        assertEquals(2, nextBoot.unchanged);
        assertEquals(1, nextBoot.preserved);
        store.setProperty("display_manager", "modified", "shell", false);
        Files.writeString(file, "{\"owned\":\"second\"}");
        var update = GlobalDeviceConfig.apply(dir, store);
        assertEquals(1, update.updated);
        assertEquals(1, update.preserved);
        assertEquals(Map.of("owned", "second", "modified", "shell", "existing", "same"),
                store.values.get("display_manager"));
        Files.delete(file);
        Files.delete(dir);
        var removal = GlobalDeviceConfig.apply(dir, store);
        assertEquals(1, removal.removed);
        assertEquals(Map.of("modified", "shell", "existing", "same"),
                store.values.get("display_manager"));
    }

    @Test
    public void rollbackAfterInterruptedInstall() throws Exception {
        Path dir = folder.newFolder().toPath();
        Path file = dir.resolve("netd_native.json");
        Files.writeString(file, "{\"dot_validation_latency_factor\":\"-1\"}");
        for (int fail = 1; fail <= 3; fail++) {
            Store store = new Store();
            store.failWrite = fail;
            assertThrows(IOException.class, () -> GlobalDeviceConfig.apply(dir, store));
            Files.delete(file);
            GlobalDeviceConfig.apply(dir, store);
            assertEquals(Map.of(), store.values.getOrDefault("netd_native", Map.of()));
            Files.writeString(file, "{\"dot_validation_latency_factor\":\"-1\"}");
        }
    }

    @Test
    public void interruptedUpdateFinishesOwnershipRecord() throws Exception {
        Path dir = folder.newFolder().toPath();
        Path file = dir.resolve("netd_native.json");
        Store store = new Store();
        Files.writeString(file, "{\"key\":\"first\"}");
        GlobalDeviceConfig.apply(dir, store);

        Files.writeString(file, "{\"key\":\"second\"}");
        store.failWrite = store.writes + 3; // The flag write succeeds, the ownership commit fails.
        assertThrows(IOException.class, () -> GlobalDeviceConfig.apply(dir, store));
        int writes = store.writes;
        assertEquals(1, GlobalDeviceConfig.apply(dir, store).unchanged);
        assertEquals(writes + 1, store.writes);

        // A separate writer can now restore the old value and retain it across boots.
        store.setProperty("netd_native", "key", "first", false);
        assertEquals(1, GlobalDeviceConfig.apply(dir, store).preserved);
        assertEquals("first", store.getProperties("netd_native").getString("key", null));
    }

    @Test
    public void malformedSnapshotPreservesPreviousValues() throws Exception {
        Path dir = folder.newFolder().toPath();
        Store store = new Store();
        Files.writeString(dir.resolve("netd_native.json"), "{\"key\":\"value\"}");
        GlobalDeviceConfig.apply(dir, store);
        Files.delete(dir.resolve("netd_native.json"));
        Files.writeString(dir.resolve("display_manager.json"), "{");
        assertThrows(JSONException.class, () -> GlobalDeviceConfig.apply(dir, store));
        assertEquals(Map.of("key", "value"), store.values.get("netd_native"));
    }
}
