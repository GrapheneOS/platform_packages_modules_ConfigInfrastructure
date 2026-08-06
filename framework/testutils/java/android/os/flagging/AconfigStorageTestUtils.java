/*
 * Copyright (C) 2026 The Android Open Source Project
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *      http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package android.os.flagging;

import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.List;

import android.aconfig.storage.FlagTable;
import android.aconfig.storage.FlagValueList;
import android.aconfig.storage.PackageTable;

public final class AconfigStorageTestUtils {
    private static final List<String> sRegisteredPackages = new ArrayList<>();

    private AconfigStorageTestUtils() {}

    public static void registerStorageFiles(
            String packageName, byte[] packageMapBytes, byte[] flagMapBytes, byte[] flagValBytes) {
        PackageTable pTable = PackageTable.fromBytes(ByteBuffer.wrap(packageMapBytes));
        FlagTable fTable = FlagTable.fromBytes(ByteBuffer.wrap(flagMapBytes));
        FlagValueList fValList = FlagValueList.fromBytes(ByteBuffer.wrap(flagValBytes));

        try {
            AconfigPackageInternal.addStorageFilesForTesting(packageName, pTable, fTable, fValList);
        } catch (ClassCastException e) {
            System.err.println("Failed to register in AconfigPackageInternal: " + e.getMessage());
        }
        try {
            PlatformAconfigPackageInternal.addStorageFilesForTesting(packageName, pTable, fTable, fValList);
        } catch (ClassCastException e) {
            System.err.println("Failed to register in PlatformAconfigPackageInternal: " + e.getMessage());
        }
        synchronized (sRegisteredPackages) {
            sRegisteredPackages.add(packageName);
        }
    }

    public static void reset() {
        synchronized (sRegisteredPackages) {
            for (String packageName : sRegisteredPackages) {
                AconfigPackageInternal.removeStorageFilesForTesting(packageName);
                PlatformAconfigPackageInternal.removeStorageFilesForTesting(packageName);
            }
            sRegisteredPackages.clear();
        }
    }
}
