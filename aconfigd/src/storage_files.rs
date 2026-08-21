/*
 * Copyright (C) 2024 The Android Open Source Project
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

use crate::AconfigdError;
use crate::utils::{
    copy_file, get_file_mtime, get_files_digest, read_pb_from_file, remove_file, write_pb_to_file,
};
use aconfig_storage_file::{
    FlagInfoBit, FlagValueSummary, FlagValueType, list_flags, list_flags_with_info,
};
use aconfig_storage_read_api::{
    get_boolean_flag_value, get_flag_read_context, get_int64_flag_value, get_package_read_context,
    get_storage_file_version, map_file,
};
use aconfig_storage_write_api::{
    map_mutable_storage_file, set_boolean_flag_value, set_flag_has_local_override,
    set_flag_has_server_override, set_int64_flag_value,
};
use aconfigd_protos::{
    ProtoFlagOverride, ProtoGroupMapping, ProtoGroupMappingGroup, ProtoGroupMappingPackageMembers,
    ProtoLocalFlagOverrides, ProtoPersistStorageRecord,
};
use anyhow::anyhow;
use log::{debug, warn};
use memmap2::{Mmap, MmapMut};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub(crate) struct FlagKey {
    pub package_name: String,
    pub flag_name: String,
}

#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub(crate) struct GroupMappingTable {
    pub group_to_members: HashMap<FlagKey, Vec<FlagKey>>,
    pub member_to_group: HashMap<FlagKey, FlagKey>,
}

impl GroupMappingTable {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn add_mapping(&mut self, member: FlagKey, group: FlagKey) {
        self.group_to_members.entry(group.clone()).or_default().push(member.clone());
        self.member_to_group.insert(member, group);
    }
}

// In memory data structure for storage file locations for each container
#[derive(PartialEq, Debug, Clone)]
pub(crate) struct StorageRecord {
    pub version: u32,
    pub container: String,            // container name
    pub default_package_map: PathBuf, // default package map file
    pub default_flag_map: PathBuf,    // default flag map file
    pub default_flag_val: PathBuf,    // default flag val file
    pub default_flag_info: PathBuf,   // default flag info file
    pub default_flags_pb: PathBuf,    // default aconfig_flags.pb file
    pub persist_package_map: PathBuf, // persist package.map file
    pub persist_flag_map: PathBuf,    // persist flag.map file
    pub persist_flag_val: PathBuf,    // persist flag.val file
    pub persist_flag_info: PathBuf,   // persist flag.info file
    pub persist_group_pb: PathBuf,    // persist group.pb file
    pub local_overrides: PathBuf,     // local overrides pb file
    pub boot_flag_val: PathBuf,       // boot flag.val file
    pub boot_flag_info: PathBuf,      // boot flag.info file
    pub digest: String,               // hash for all default storage files
}

// Storage files for a particular container
#[derive(Debug)]
pub(crate) struct StorageFiles {
    pub storage_record: StorageRecord,
    pub package_map: Option<Mmap>,
    pub flag_map: Option<Mmap>,
    pub flag_val: Option<Mmap>,                  // default flag value file
    pub boot_flag_val: Option<Mmap>,             // boot flag value file
    pub boot_flag_info: Option<Mmap>,            // boot flag info file
    pub persist_flag_val: Option<MmapMut>,       // persist flag value file
    pub persist_flag_info: Option<MmapMut>,      // persist flag info file
    pub mutable_boot_flag_val: Option<MmapMut>,  // mutable boot flag value file
    pub mutable_boot_flag_info: Option<MmapMut>, // mutable boot flag info file
    pub group_mapping_table: Option<GroupMappingTable>,
}

// Compare two options of mmap/mmapmut
fn same_mmap_contents<T: std::ops::Deref<Target = [u8]>>(
    opt_a: &Option<T>,
    opt_b: &Option<T>,
) -> bool {
    match (opt_a, opt_b) {
        (Some(map_a), Some(map_b)) => map_a[..] == map_b[..],
        (None, None) => true,
        _ => false,
    }
}

impl PartialEq for StorageFiles {
    fn eq(&self, other: &Self) -> bool {
        self.storage_record == other.storage_record
            && self.group_mapping_table == other.group_mapping_table
            && same_mmap_contents(&self.package_map, &other.package_map)
            && same_mmap_contents(&self.flag_map, &other.flag_map)
            && same_mmap_contents(&self.flag_val, &other.flag_val)
            && same_mmap_contents(&self.boot_flag_val, &other.boot_flag_val)
            && same_mmap_contents(&self.boot_flag_info, &other.boot_flag_info)
            && same_mmap_contents(&self.persist_flag_val, &other.persist_flag_val)
            && same_mmap_contents(&self.persist_flag_info, &other.persist_flag_info)
            && same_mmap_contents(&self.mutable_boot_flag_val, &other.mutable_boot_flag_val)
            && same_mmap_contents(&self.mutable_boot_flag_info, &other.mutable_boot_flag_info)
    }
}

// Package and flag query context
#[derive(PartialEq, Debug)]
pub(crate) struct PackageFlagContext {
    pub package: String,
    pub flag: String,
    pub package_exists: bool,
    pub flag_exists: bool,
    pub value_type: FlagValueType,
    pub flag_index: u32,
}

// Flag snapshot in storage
#[derive(PartialEq, Debug, Clone)]
pub(crate) struct FlagSnapshot {
    pub container: String,
    pub package: String,
    pub flag: String,
    pub server_value: String,
    pub local_value: String,
    pub boot_value: String,
    pub default_value: String,
    pub is_readwrite: Option<bool>,
    pub has_server_override: Option<bool>,
    pub has_local_override: Option<bool>,
    pub has_boot_local_override: Option<bool>,
    pub has_group_override: Option<bool>,
    pub grouped_by: Option<FlagKey>,
    pub is_group_flag: Option<bool>,
}

impl StorageFiles {
    /// Constructor from a container
    pub(crate) fn from_container(
        container: &str,
        package_map: &Path,
        flag_map: &Path,
        flag_val: &Path,
        flag_info: &Path,
        flags_pb: &Path,
        root_dir: &Path,
    ) -> Result<Self, AconfigdError> {
        debug!("create storage files object from container {}", container);
        let version =
            get_storage_file_version(&flag_val.display().to_string()).map_err(|errmsg| {
                AconfigdError::FailToGetFileVersion { file: flag_val.display().to_string(), errmsg }
            })?;

        let mut files_to_digest = vec![package_map, flag_map, flag_val, flag_info];
        if aconfig_flags_rust::enable_aconfig_flag_grouping() {
            files_to_digest.push(flags_pb);
        }

        let record = StorageRecord {
            version,
            container: container.to_string(),
            default_package_map: package_map.to_path_buf(),
            default_flag_map: flag_map.to_path_buf(),
            default_flag_val: flag_val.to_path_buf(),
            default_flag_info: flag_info.to_path_buf(),
            default_flags_pb: flags_pb.to_path_buf(),
            persist_package_map: root_dir.join("maps").join(container.to_string() + ".package.map"),
            persist_flag_map: root_dir.join("maps").join(container.to_string() + ".flag.map"),
            persist_flag_val: root_dir.join("flags").join(container.to_string() + ".val"),
            persist_flag_info: root_dir.join("flags").join(container.to_string() + ".info"),
            persist_group_pb: root_dir.join("maps").join(container.to_string() + ".group.pb"),
            local_overrides: root_dir
                .join("flags")
                .join(container.to_string() + "_local_overrides.pb"),
            boot_flag_val: root_dir.join("boot").join(container.to_string() + ".val"),
            boot_flag_info: root_dir.join("boot").join(container.to_string() + ".info"),
            digest: get_files_digest(&files_to_digest[..])?,
        };

        debug!("copy {} storage files to persist and boot directories", container);
        copy_file(package_map, &record.persist_package_map, 0o444, true)?;
        copy_file(flag_map, &record.persist_flag_map, 0o444, true)?;
        copy_file(flag_val, &record.persist_flag_val, 0o644, true)?;
        copy_file(flag_info, &record.persist_flag_info, 0o644, true)?;
        copy_file(flag_val, &record.boot_flag_val, 0o644, true)?;
        copy_file(flag_info, &record.boot_flag_info, 0o644, true)?;

        let pb = ProtoLocalFlagOverrides::new();
        write_pb_to_file::<ProtoLocalFlagOverrides>(&pb, &record.local_overrides)?;

        let files = Self {
            storage_record: record,
            package_map: None,
            flag_map: None,
            flag_val: None,
            boot_flag_val: None,
            boot_flag_info: None,
            persist_flag_val: None,
            persist_flag_info: None,
            mutable_boot_flag_val: None,
            mutable_boot_flag_info: None,
            group_mapping_table: None,
        };

        Ok(files)
    }

    /// Constructor from a pb record
    pub(crate) fn from_pb(
        pb: &ProtoPersistStorageRecord,
        root_dir: &Path,
    ) -> Result<Self, AconfigdError> {
        debug!("create {} storage files object from pb entry", pb.container());
        let record = StorageRecord {
            version: pb.version(),
            container: pb.container().to_string(),
            default_package_map: PathBuf::from(pb.package_map()),
            default_flag_map: PathBuf::from(pb.flag_map()),
            default_flag_val: PathBuf::from(pb.flag_val()),
            default_flag_info: PathBuf::from(pb.flag_info()),
            default_flags_pb: PathBuf::from(pb.flags_pb()),
            persist_package_map: root_dir
                .join("maps")
                .join(pb.container().to_string() + ".package.map"),
            persist_flag_map: root_dir.join("maps").join(pb.container().to_string() + ".flag.map"),
            persist_flag_val: root_dir.join("flags").join(pb.container().to_string() + ".val"),
            persist_flag_info: root_dir.join("flags").join(pb.container().to_string() + ".info"),
            persist_group_pb: root_dir.join("maps").join(pb.container().to_string() + ".group.pb"),
            local_overrides: root_dir
                .join("flags")
                .join(pb.container().to_string() + "_local_overrides.pb"),
            boot_flag_val: root_dir.join("boot").join(pb.container().to_string() + ".val"),
            boot_flag_info: root_dir.join("boot").join(pb.container().to_string() + ".info"),
            digest: pb.digest().to_string(),
        };

        Ok(Self {
            storage_record: record,
            package_map: None,
            flag_map: None,
            flag_val: None,
            boot_flag_val: None,
            boot_flag_info: None,
            persist_flag_val: None,
            persist_flag_info: None,
            mutable_boot_flag_val: None,
            mutable_boot_flag_info: None,
            group_mapping_table: None,
        })
    }

    /// Get group mapping table lazily
    pub(crate) fn get_group_mapping_table(
        &mut self,
    ) -> Result<Option<&GroupMappingTable>, AconfigdError> {
        if !aconfig_flags_rust::enable_aconfig_flag_grouping() {
            return Ok(None);
        }
        if self.group_mapping_table.is_none() {
            let flags_pb_path = &self.storage_record.default_flags_pb;
            let group_pb_cache_path = &self.storage_record.persist_group_pb;
            if flags_pb_path.exists() || group_pb_cache_path.exists() {
                let table =
                    Self::get_or_create_group_mapping_cache(flags_pb_path, group_pb_cache_path)?;
                self.group_mapping_table = Some(table);
            } else {
                self.group_mapping_table = Some(GroupMappingTable::new());
            }
        }
        Ok(self.group_mapping_table.as_ref())
    }

    /// Extract group mappings from aconfig_flags.pb
    pub(crate) fn extract_group_mappings_from_flags_pb(
        flags_pb_path: &Path,
    ) -> Result<GroupMappingTable, AconfigdError> {
        let parsed_flags = read_pb_from_file::<aconfig_protos::ProtoParsedFlags>(flags_pb_path)?;
        let mut table = GroupMappingTable::new();
        for flag in parsed_flags.parsed_flag.iter() {
            if let Some(group_info) = flag.group_info.as_ref() {
                if group_info.is_group_activated() && group_info.group.is_some() {
                    let group_ref = group_info.group.as_ref().unwrap();
                    let group_key = FlagKey {
                        package_name: group_ref.package().to_string(),
                        flag_name: group_ref.name().to_string(),
                    };
                    let member_key = FlagKey {
                        package_name: flag.package().to_string(),
                        flag_name: flag.name().to_string(),
                    };
                    table.add_mapping(member_key, group_key);
                }
            }
        }
        Ok(table)
    }

    /// Get or create compact group mapping cache (.group.pb)
    pub(crate) fn get_or_create_group_mapping_cache(
        flags_pb_path: &Path,
        group_pb_cache_path: &Path,
    ) -> Result<GroupMappingTable, AconfigdError> {
        if !aconfig_flags_rust::enable_aconfig_flag_grouping() {
            return Ok(GroupMappingTable::new());
        }

        if group_pb_cache_path.exists() {
            if let Ok(pb) = read_pb_from_file::<ProtoGroupMapping>(group_pb_cache_path) {
                let mut table = GroupMappingTable::new();
                for group in pb.groups.iter() {
                    let group_key = FlagKey {
                        package_name: group.group_package().to_string(),
                        flag_name: group.group_flag().to_string(),
                    };
                    for pkg_members in group.package_members.iter() {
                        let pkg_name = pkg_members.package();
                        for flag_name in pkg_members.flag_names.iter() {
                            let member_key = FlagKey {
                                package_name: pkg_name.to_string(),
                                flag_name: flag_name.clone(),
                            };
                            table.add_mapping(member_key, group_key.clone());
                        }
                    }
                }
                return Ok(table);
            }
        }

        if !flags_pb_path.exists() {
            return Ok(GroupMappingTable::new());
        }

        let table = Self::extract_group_mappings_from_flags_pb(flags_pb_path)?;

        let mut pb = ProtoGroupMapping::new();
        for (group, members) in &table.group_to_members {
            let mut group_pb = ProtoGroupMappingGroup::new();
            group_pb.set_group_package(group.package_name.clone());
            group_pb.set_group_flag(group.flag_name.clone());

            let mut pkg_map: HashMap<&str, Vec<String>> = HashMap::new();
            for member in members {
                pkg_map.entry(&member.package_name).or_default().push(member.flag_name.clone());
            }

            for (pkg_name, flag_names) in pkg_map {
                let mut pkg_members = ProtoGroupMappingPackageMembers::new();
                pkg_members.set_package(pkg_name.to_string());
                for flag_name in flag_names {
                    pkg_members.flag_names.push(flag_name);
                }
                group_pb.package_members.push(pkg_members);
            }
            pb.groups.push(group_pb);
        }
        let _ = write_pb_to_file(&pb, group_pb_cache_path);

        Ok(table)
    }

    /// Get immutable file mapping of a file.
    ///
    /// # Safety
    ///
    /// The memory mapped file may have undefined behavior if there are writes to the underlying
    /// file after being mapped. Ensure no writes can happen to the underlying file that is memory
    /// mapped while this mapping stays alive to guarantee safety.
    unsafe fn get_immutable_file_mapping(file_path: &Path) -> Result<Mmap, AconfigdError> {
        // SAFETY: As per the safety comment, there are no other writes to the underlying file.
        unsafe {
            map_file(&file_path.display().to_string()).map_err(|errmsg| {
                AconfigdError::FailToMapFile { file: file_path.display().to_string(), errmsg }
            })
        }
    }

    /// Get package map memory mapping.
    fn get_package_map(&mut self) -> Result<&Mmap, AconfigdError> {
        if self.package_map.is_none() {
            // SAFETY: Here it is safe as package map files are always read only.
            self.package_map = unsafe {
                Some(Self::get_immutable_file_mapping(&self.storage_record.persist_package_map)?)
            };
        }
        Ok(self.package_map.as_ref().unwrap())
    }

    /// Get flag map memory mapping.
    fn get_flag_map(&mut self) -> Result<&Mmap, AconfigdError> {
        if self.flag_map.is_none() {
            // SAFETY: Here it is safe as flag map files are always read only.
            self.flag_map = unsafe {
                Some(Self::get_immutable_file_mapping(&self.storage_record.persist_flag_map)?)
            };
        }
        Ok(self.flag_map.as_ref().unwrap())
    }

    /// Get default flag value memory mapping.
    fn get_flag_val(&mut self) -> Result<&Mmap, AconfigdError> {
        if self.flag_val.is_none() {
            // SAFETY: Here it is safe as default flag value files are always read only.
            self.flag_val = unsafe {
                Some(Self::get_immutable_file_mapping(&self.storage_record.default_flag_val)?)
            };
        }
        Ok(self.flag_val.as_ref().unwrap())
    }

    /// Get boot flag value memory mapping.
    ///
    /// # Safety
    ///
    /// The memory mapped file may have undefined behavior if there are writes to the underlying
    /// file after being mapped. Ensure no writes can happen to the underlying file that is memory
    /// mapped while this mapping stays alive to guarantee safety.
    unsafe fn get_boot_flag_val(&mut self) -> Result<&Mmap, AconfigdError> {
        if self.boot_flag_val.is_none() {
            // SAFETY: As per the safety comment, there are no other writes to the underlying file.
            self.boot_flag_val = unsafe {
                Some(Self::get_immutable_file_mapping(&self.storage_record.boot_flag_val)?)
            };
        }
        Ok(self.boot_flag_val.as_ref().unwrap())
    }

    /// Get boot flag info memory mapping.
    ///
    /// # Safety
    ///
    /// The memory mapped file may have undefined behavior if there are writes to the underlying
    /// file after being mapped. Ensure no writes can happen to the underlying file that is memory
    /// mapped while this mapping stays alive to guarantee safety.
    unsafe fn get_boot_flag_info(&mut self) -> Result<&Mmap, AconfigdError> {
        if self.boot_flag_info.is_none() {
            // SAFETY: As per the safety comment, there are no other writes to the underlying file.
            self.boot_flag_info = unsafe {
                Some(Self::get_immutable_file_mapping(&self.storage_record.boot_flag_info)?)
            };
        }
        Ok(self.boot_flag_info.as_ref().unwrap())
    }

    /// Get mutable file mapping of a file.
    ///
    /// # Safety
    ///
    /// The memory mapped file may have undefined behavior if there are writes to this
    /// file not thru this memory mapped file or there are concurrent writes to this
    /// memory mapped file. Ensure all writes to the underlying file are thru this memory
    /// mapped file and there are no concurrent writes.
    pub(crate) unsafe fn get_mutable_file_mapping(
        file_path: &Path,
    ) -> Result<MmapMut, AconfigdError> {
        // SAFETY: As per the safety comment, there are no other writes to the underlying file.
        unsafe {
            map_mutable_storage_file(&file_path.display().to_string()).map_err(|errmsg| {
                AconfigdError::FailToMapFile { file: file_path.display().to_string(), errmsg }
            })
        }
    }

    /// Get persist flag value memory mapping.
    fn get_persist_flag_val(&mut self) -> Result<&mut MmapMut, AconfigdError> {
        if self.persist_flag_val.is_none() {
            // SAFETY: safety is ensured that all writes to the persist file is thru this
            // memory mapping, and there are no concurrent writes
            self.persist_flag_val = unsafe {
                Some(Self::get_mutable_file_mapping(&self.storage_record.persist_flag_val)?)
            };
        }
        Ok(self.persist_flag_val.as_mut().unwrap())
    }

    /// Get persist flag info memory mapping.
    fn get_persist_flag_info(&mut self) -> Result<&mut MmapMut, AconfigdError> {
        if self.persist_flag_info.is_none() {
            // SAFETY: safety is ensured that all writes to the persist file is thru this
            // memory mapping, and there are no concurrent writes
            self.persist_flag_info = unsafe {
                Some(Self::get_mutable_file_mapping(&self.storage_record.persist_flag_info)?)
            };
        }
        Ok(self.persist_flag_info.as_mut().unwrap())
    }

    /// Get mutable boot flag value memory mapping.
    pub(crate) fn get_mutable_boot_flag_val(&mut self) -> Result<&mut MmapMut, AconfigdError> {
        if self.mutable_boot_flag_val.is_none() {
            // SAFETY: safety is ensured that all writes to the persist file is thru this
            // memory mapping, and there are no concurrent writes
            self.mutable_boot_flag_val = unsafe {
                Some(Self::get_mutable_file_mapping(&self.storage_record.boot_flag_val)?)
            };
        }
        Ok(self.mutable_boot_flag_val.as_mut().unwrap())
    }

    /// Get mutable boot flag info memory mapping.
    fn get_mutable_boot_flag_info(&mut self) -> Result<&mut MmapMut, AconfigdError> {
        if self.mutable_boot_flag_info.is_none() {
            // SAFETY: safety is ensured that all writes to the persist file is thru this
            // memory mapping, and there are no concurrent writes
            self.mutable_boot_flag_info = unsafe {
                Some(Self::get_mutable_file_mapping(&self.storage_record.boot_flag_info)?)
            };
        }
        Ok(self.mutable_boot_flag_info.as_mut().unwrap())
    }

    /// Get package and flag query context
    pub(crate) fn get_package_flag_context(
        &mut self,
        package: &str,
        flag: &str,
    ) -> Result<PackageFlagContext, AconfigdError> {
        let mut context = PackageFlagContext {
            package: package.to_string(),
            flag: flag.to_string(),
            package_exists: false,
            flag_exists: false,
            value_type: FlagValueType::Boolean,
            flag_index: 0,
        };

        if package.is_empty() {
            return Ok(context);
        }

        let package_context =
            get_package_read_context(self.get_package_map()?, package).map_err(|errmsg| {
                AconfigdError::FailToGetPackageContext { package: package.to_string(), errmsg }
            })?;

        if let Some(pkg) = package_context {
            context.package_exists = true;
            if flag.is_empty() {
                return Ok(context);
            }

            let flag_context = get_flag_read_context(self.get_flag_map()?, pkg.package_id, flag)
                .map_err(|errmsg| AconfigdError::FailToGetFlagContext {
                    flag: package.to_string() + "." + flag,
                    errmsg,
                })?;

            if let Some(flg) = flag_context {
                context.flag_exists = true;
                context.value_type = FlagValueType::try_from(flg.flag_type).map_err(|errmsg| {
                    AconfigdError::InvalidFlagValueType {
                        flag: package.to_string() + "." + flag,
                        errmsg,
                    }
                })?;
                context.flag_index = pkg.boolean_start_index + flg.flag_index as u32;
            }
        } else {
            debug!(
                "failed to find package {} in container {}",
                package, self.storage_record.container
            );
        }

        Ok(context)
    }

    /// Check if has an aconfig package
    pub(crate) fn has_package(&mut self, package: &str) -> Result<bool, AconfigdError> {
        let context = self.get_package_flag_context(package, "")?;
        Ok(context.package_exists)
    }

    /// Get flag attribute bitfield
    pub(crate) fn get_flag_attribute(
        &mut self,
        context: &PackageFlagContext,
    ) -> Result<u8, AconfigdError> {
        if !context.flag_exists {
            return Err(AconfigdError::FlagDoesNotExist {
                flag: context.package.to_string() + "." + &context.flag,
            });
        }

        let flag_info_file = self.get_persist_flag_info()?;
        Ok(aconfig_storage_read_api::get_flag_attribute(
            flag_info_file,
            context.value_type,
            context.flag_index,
        )
        .map_err(|errmsg| AconfigdError::FailToGetFlagAttribute {
            flag: context.package.to_string() + "." + &context.flag,
            errmsg,
        })?)
    }

    /// Get boot flag attribute bitfield
    pub(crate) fn get_boot_flag_attribute(
        &mut self,
        context: &PackageFlagContext,
    ) -> Result<u8, AconfigdError> {
        if !context.flag_exists {
            return Err(AconfigdError::FlagDoesNotExist {
                flag: context.package.to_string() + "." + &context.flag,
            });
        }

        // SAFETY: This read is inherently safe from race conditions because it runs inside
        // aconfigd. The process is single-threaded and is the only one having write access to
        // these boot files.
        let flag_info_file = unsafe { self.get_boot_flag_info()? };
        Ok(aconfig_storage_read_api::get_flag_attribute(
            flag_info_file,
            context.value_type,
            context.flag_index,
        )
        .map_err(|errmsg| AconfigdError::FailToGetFlagAttribute {
            flag: context.package.to_string() + "." + &context.flag,
            errmsg,
        })?)
    }

    /// Get flag value from a mapped file
    fn get_flag_value_from_file(
        file: &[u8],
        context: &PackageFlagContext,
    ) -> Result<String, AconfigdError> {
        if !context.flag_exists {
            return Err(AconfigdError::FlagDoesNotExist {
                flag: context.package.to_string() + "." + &context.flag,
            });
        }

        match context.value_type {
            FlagValueType::Boolean => {
                let value = get_boolean_flag_value(file, context.flag_index).map_err(|errmsg| {
                    AconfigdError::FailToGetFlagValue {
                        flag: context.package.to_string() + "." + &context.flag,
                        errmsg,
                    }
                })?;
                if value { Ok(String::from("true")) } else { Ok(String::from("false")) }
            }
            FlagValueType::Int64 => {
                let value = get_int64_flag_value(file, context.flag_index).map_err(|errmsg| {
                    AconfigdError::FailToGetFlagValue {
                        flag: context.package.to_string() + "." + &context.flag,
                        errmsg,
                    }
                })?;
                Ok(value.to_string())
            }
        }
    }

    /// Get server flag value
    pub(crate) fn get_server_flag_value(
        &mut self,
        context: &PackageFlagContext,
    ) -> Result<String, AconfigdError> {
        let attribute = self.get_flag_attribute(context)?;
        if (attribute & FlagInfoBit::HasServerOverride as u8) == 0 {
            return Ok(String::new());
        }

        let flag_val_file = self.get_persist_flag_val()?;
        Self::get_flag_value_from_file(flag_val_file, context)
    }

    /// Get boot flag value
    pub(crate) fn get_boot_flag_value(
        &mut self,
        context: &PackageFlagContext,
    ) -> Result<String, AconfigdError> {
        // SAFETY: safety is ensured as we are only read from the memory mapping
        let flag_val_file = unsafe { self.get_boot_flag_val()? };
        Self::get_flag_value_from_file(flag_val_file, context)
    }

    /// Get default flag value
    pub(crate) fn get_default_flag_value(
        &mut self,
        context: &PackageFlagContext,
    ) -> Result<String, AconfigdError> {
        let flag_val_file = self.get_flag_val()?;
        Self::get_flag_value_from_file(flag_val_file, context)
    }

    /// Get local flag value
    pub(crate) fn get_local_flag_value(
        &mut self,
        context: &PackageFlagContext,
    ) -> Result<String, AconfigdError> {
        let attribute = self.get_flag_attribute(context)?;
        if (attribute & FlagInfoBit::HasLocalOverride as u8) == 0 {
            return Ok(String::new());
        }

        let pb =
            read_pb_from_file::<ProtoLocalFlagOverrides>(&self.storage_record.local_overrides)?;

        for entry in pb.overrides {
            if entry.package_name() == context.package && entry.flag_name() == context.flag {
                return Ok(String::from(entry.flag_value()));
            }
        }

        Err(AconfigdError::FlagHasNoLocalOverride {
            flag: context.package.to_string() + "." + &context.flag,
        })
    }

    /// Set flag value to file
    pub(crate) fn set_flag_value_to_file(
        file: &mut MmapMut,
        context: &PackageFlagContext,
        value: &str,
    ) -> Result<(), AconfigdError> {
        match context.value_type {
            FlagValueType::Boolean => {
                if value != "true" && value != "false" {
                    return Err(AconfigdError::InvalidFlagValue {
                        flag: context.package.to_string() + "." + &context.flag,
                        value: value.to_string(),
                    });
                }

                set_boolean_flag_value(file, context.flag_index, value == "true").map_err(
                    |errmsg| AconfigdError::FailToSetFlagValue {
                        flag: context.package.to_string() + "." + &context.flag,
                        errmsg,
                    },
                )?;
            }
            FlagValueType::Int64 => match value.parse::<i64>() {
                Ok(num) => set_int64_flag_value(file, context.flag_index, num).map_err(|errmsg| {
                    AconfigdError::FailToSetFlagValue {
                        flag: context.package.to_string() + "." + &context.flag,
                        errmsg,
                    }
                }),
                Err(_) => {
                    return Err(AconfigdError::InvalidFlagValue {
                        flag: context.package.to_string() + "." + &context.flag,
                        value: value.to_string(),
                    });
                }
            }?,
        }

        Ok(())
    }

    /// Set flag has server override to file
    fn set_flag_has_server_override_to_file(
        file: &mut MmapMut,
        context: &PackageFlagContext,
        value: bool,
    ) -> Result<(), AconfigdError> {
        set_flag_has_server_override(file, context.value_type, context.flag_index, value).map_err(
            |errmsg| AconfigdError::FailToSetFlagHasServerOverride {
                flag: context.package.to_string() + "." + &context.flag,
                errmsg,
            },
        )?;

        Ok(())
    }

    /// Set flag has local override to file
    pub(crate) fn set_flag_has_local_override_to_file(
        file: &mut MmapMut,
        context: &PackageFlagContext,
        value: bool,
    ) -> Result<(), AconfigdError> {
        set_flag_has_local_override(file, context.value_type, context.flag_index, value).map_err(
            |errmsg| AconfigdError::FailToSetFlagHasLocalOverride {
                flag: context.package.to_string() + "." + &context.flag,
                errmsg,
            },
        )?;

        Ok(())
    }

    /// Server override a flag
    pub(crate) fn stage_server_override(
        &mut self,
        context: &PackageFlagContext,
        value: &str,
    ) -> Result<(), AconfigdError> {
        debug!(
            "staging server override for flag {} with value {}",
            context.package.to_string() + "." + &context.flag,
            value
        );
        let attribute = self.get_flag_attribute(context)?;
        if (attribute & FlagInfoBit::IsReadWrite as u8) == 0 {
            return Err(AconfigdError::FlagIsReadOnly {
                flag: context.package.to_string() + "." + &context.flag,
            });
        }

        let flag_val_file = self.get_persist_flag_val()?;
        let current_value =
            get_boolean_flag_value(flag_val_file, context.flag_index).map_err(|errmsg| {
                AconfigdError::FailToGetFlagValue {
                    flag: context.package.to_string() + "." + &context.flag,
                    errmsg,
                }
            })?;
        if current_value != (value == "true") {
            Self::set_flag_value_to_file(flag_val_file, context, value)?;
        }

        if (attribute & FlagInfoBit::HasServerOverride as u8) == 0 {
            let flag_info_file = self.get_persist_flag_info()?;
            Self::set_flag_has_server_override_to_file(flag_info_file, context, true)?;
        }

        Ok(())
    }

    /// Stage local override of a flag
    pub(crate) fn stage_local_override(
        &mut self,
        context: &PackageFlagContext,
        value: &str,
    ) -> Result<(), AconfigdError> {
        debug!(
            "staging local override for flag {} with value {}",
            context.package.to_string() + "." + &context.flag,
            value
        );
        let attribute = self.get_flag_attribute(context)?;
        if (attribute & FlagInfoBit::IsReadWrite as u8) == 0 {
            return Err(AconfigdError::FlagIsReadOnly {
                flag: context.package.to_string() + "." + &context.flag,
            });
        }

        let mut pb =
            read_pb_from_file::<ProtoLocalFlagOverrides>(&self.storage_record.local_overrides)?;
        match pb.overrides.iter_mut().find(|entry| {
            entry.package_name() == context.package && entry.flag_name() == context.flag
        }) {
            Some(entry) => {
                if entry.flag_value() != value {
                    entry.set_flag_value(String::from(value));
                    write_pb_to_file::<ProtoLocalFlagOverrides>(
                        &pb,
                        &self.storage_record.local_overrides,
                    )?;
                }
            }
            None => {
                let mut new_entry = ProtoFlagOverride::new();
                new_entry.set_package_name(context.package.clone());
                new_entry.set_flag_name(context.flag.clone());
                new_entry.set_flag_value(String::from(value));
                pb.overrides.push(new_entry);
                write_pb_to_file::<ProtoLocalFlagOverrides>(
                    &pb,
                    &self.storage_record.local_overrides,
                )?;
            }
        }

        if (attribute & FlagInfoBit::HasLocalOverride as u8) == 0 {
            let flag_info_file = self.get_persist_flag_info()?;
            Self::set_flag_has_local_override_to_file(flag_info_file, context, true)?;
        }

        Ok(())
    }

    /// Stage and apply local override of a flag
    pub(crate) fn stage_and_apply_local_override(
        &mut self,
        context: &PackageFlagContext,
        value: &str,
    ) -> Result<(), AconfigdError> {
        self.stage_local_override(&context, value)?;

        debug!(
            "apply local override for flag {} with value {}",
            context.package.to_string() + "." + &context.flag,
            value
        );
        let mut mut_boot_flag_val = self.get_mutable_boot_flag_val()?;
        Self::set_flag_value_to_file(&mut mut_boot_flag_val, &context, value)?;
        let mut mut_boot_flag_info = self.get_mutable_boot_flag_info()?;
        Self::set_flag_has_local_override_to_file(&mut mut_boot_flag_info, &context, true)?;

        if aconfig_flags_rust::enable_aconfig_flag_grouping() {
            let flag_key =
                FlagKey { package_name: context.package.clone(), flag_name: context.flag.clone() };
            if let Some(table) = self.get_group_mapping_table()?.cloned() {
                if let Some(members) = table.group_to_members.get(&flag_key) {
                    for member in members {
                        if self.has_package(&member.package_name)? {
                            let member_context = self.get_package_flag_context(
                                &member.package_name,
                                &member.flag_name,
                            )?;
                            if member_context.flag_exists {
                                let mut mut_boot_flag_val = self.get_mutable_boot_flag_val()?;
                                Self::set_flag_value_to_file(
                                    &mut mut_boot_flag_val,
                                    &member_context,
                                    value,
                                )?;
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Apply all staged local overrides
    fn apply_staged_local_overrides(&mut self) -> Result<(), AconfigdError> {
        debug!("apply staged local overrides for container {}", &self.storage_record.container);
        let pb =
            read_pb_from_file::<ProtoLocalFlagOverrides>(&self.storage_record.local_overrides)?;

        if !pb.overrides.is_empty() {
            warn!(
                "applying {} staged local overrides for container {}, which take precedence over server/OTA overrides",
                pb.overrides.len(),
                &self.storage_record.container
            );
        }

        for entry in pb.overrides {
            let context = self.get_package_flag_context(entry.package_name(), entry.flag_name())?;
            let mut flag_val_file = self.get_mutable_boot_flag_val()?;
            Self::set_flag_value_to_file(&mut flag_val_file, &context, entry.flag_value())?;
        }

        Ok(())
    }

    /// Check if current boot files can be reused
    fn reuse_boot_storage_files(&self) -> Result<bool, AconfigdError> {
        if !self.storage_record.boot_flag_val.exists()
            || !self.storage_record.boot_flag_info.exists()
        {
            return Ok(false);
        }

        let mut persist_mtimes = vec![
            get_file_mtime(&self.storage_record.persist_flag_val)?,
            get_file_mtime(&self.storage_record.persist_flag_info)?,
            get_file_mtime(&self.storage_record.local_overrides)?,
        ];
        if aconfig_flags_rust::enable_aconfig_flag_grouping()
            && self.storage_record.persist_group_pb.exists()
        {
            persist_mtimes.push(get_file_mtime(&self.storage_record.persist_group_pb)?);
        }

        let persist_mtime = *persist_mtimes.iter().max().unwrap();

        let boot_mtime = std::cmp::min(
            get_file_mtime(&self.storage_record.boot_flag_val)?,
            get_file_mtime(&self.storage_record.boot_flag_info)?,
        );

        Ok(boot_mtime > persist_mtime)
    }

    /// Apply both server and local overrides
    pub(crate) fn apply_all_staged_overrides(
        &mut self,
        fsync_required: bool,
    ) -> Result<(), AconfigdError> {
        if self.reuse_boot_storage_files()? {
            debug!("reuse boot storage files for container {}", &self.storage_record.container);
            return Ok(());
        }

        debug!("apply staged server overrides for container {}", &self.storage_record.container);
        copy_file(
            &self.storage_record.persist_flag_val,
            &self.storage_record.boot_flag_val,
            0o644,
            fsync_required,
        )?;
        copy_file(
            &self.storage_record.persist_flag_info,
            &self.storage_record.boot_flag_info,
            0o644,
            fsync_required,
        )?;
        self.apply_staged_local_overrides()?;

        if aconfig_flags_rust::enable_aconfig_flag_grouping() {
            if let Some(table) = self.get_group_mapping_table()?.cloned() {
                self.apply_grouping_overrides(&table)?;
            }
        }

        Ok(())
    }

    /// Apply group flag overrides to member flags in this container
    pub(crate) fn apply_grouping_overrides(
        &mut self,
        group_table: &GroupMappingTable,
    ) -> Result<(), AconfigdError> {
        if !aconfig_flags_rust::enable_aconfig_flag_grouping() {
            return Ok(());
        }
        for (member_key, group_key) in group_table.member_to_group.iter() {
            if self.has_package(&member_key.package_name)? {
                let member_context =
                    self.get_package_flag_context(&member_key.package_name, &member_key.flag_name)?;
                if member_context.flag_exists && self.has_package(&group_key.package_name)? {
                    let group_context = self
                        .get_package_flag_context(&group_key.package_name, &group_key.flag_name)?;
                    if group_context.flag_exists {
                        let group_value = self.get_boot_flag_value(&group_context)?;
                        let mut mut_boot_flag_val = self.get_mutable_boot_flag_val()?;
                        Self::set_flag_value_to_file(
                            &mut mut_boot_flag_val,
                            &member_context,
                            &group_value,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Get all current server overrides
    pub(crate) fn get_all_server_overrides(
        &mut self,
    ) -> Result<Vec<FlagValueSummary>, AconfigdError> {
        debug!("get all staged server overrides for container {}", &self.storage_record.container);
        let listed_flags = list_flags_with_info(
            &self.storage_record.persist_package_map.display().to_string(),
            &self.storage_record.persist_flag_map.display().to_string(),
            &self.storage_record.persist_flag_val.display().to_string(),
            &self.storage_record.persist_flag_info.display().to_string(),
        )
        .map_err(|errmsg| AconfigdError::FailToListFlagsWithInfo {
            container: self.storage_record.container.clone(),
            errmsg,
        })?;

        Ok(listed_flags
            .into_iter()
            .filter(|f| f.has_server_override)
            .map(|f| FlagValueSummary {
                package_name: f.package_name,
                flag_name: f.flag_name,
                flag_value: f.flag_value,
                value_type: f.value_type,
            })
            .collect())
    }

    /// Get all local overrides
    pub(crate) fn get_all_local_overrides(
        &mut self,
    ) -> Result<Vec<ProtoFlagOverride>, AconfigdError> {
        debug!("get all staged local overrides for container {}", &self.storage_record.container);
        let pb =
            read_pb_from_file::<ProtoLocalFlagOverrides>(&self.storage_record.local_overrides)?;
        Ok(pb.overrides)
    }

    /// Remove a local flag override
    pub(crate) fn remove_local_override(
        &mut self,
        context: &PackageFlagContext,
        immediate: bool,
    ) -> Result<(), AconfigdError> {
        debug!(
            "remove local override for flag {}",
            context.package.to_string() + "." + &context.flag
        );
        let attribute = self.get_flag_attribute(context)?;
        let boot_attribute = self.get_boot_flag_attribute(context)?;
        if (attribute & FlagInfoBit::HasLocalOverride as u8) == 0
            && (boot_attribute & FlagInfoBit::HasLocalOverride as u8) == 0
        {
            return Err(AconfigdError::FlagHasNoLocalOverride {
                flag: context.package.to_string() + "." + &context.flag,
            });
        }

        let mut pb =
            read_pb_from_file::<ProtoLocalFlagOverrides>(&self.storage_record.local_overrides)?;
        pb.overrides = pb
            .overrides
            .into_iter()
            .filter(|f| f.package_name() != context.package || f.flag_name() != context.flag)
            .collect();
        write_pb_to_file::<ProtoLocalFlagOverrides>(&pb, &self.storage_record.local_overrides)?;

        let flag_info_file = self.get_persist_flag_info()?;
        Self::set_flag_has_local_override_to_file(flag_info_file, context, false)?;

        if immediate {
            let value = if (attribute & FlagInfoBit::HasServerOverride as u8) == 1 {
                self.get_server_flag_value(&context)?
            } else {
                self.get_default_flag_value(&context)?
            };

            let mut mut_boot_flag_val = self.get_mutable_boot_flag_val()?;
            Self::set_flag_value_to_file(&mut mut_boot_flag_val, &context, &value)?;

            let mut mut_boot_flag_info = self.get_mutable_boot_flag_info()?;
            Self::set_flag_has_local_override_to_file(&mut mut_boot_flag_info, &context, false)?;
        }

        Ok(())
    }

    /// Remove all local flag overrides
    pub(crate) fn remove_all_local_overrides(&mut self) -> Result<(), AconfigdError> {
        debug!("remove all local overrides for container {}", &self.storage_record.container);
        let pb =
            read_pb_from_file::<ProtoLocalFlagOverrides>(&self.storage_record.local_overrides)?;

        for entry in pb.overrides {
            let context = self.get_package_flag_context(entry.package_name(), entry.flag_name())?;
            let attribute = self.get_flag_attribute(&context)?;
            if (attribute & FlagInfoBit::HasLocalOverride as u8) == 0 {
                return Err(AconfigdError::FlagHasNoLocalOverride {
                    flag: context.package.to_string() + "." + &context.flag,
                });
            }

            let flag_info_file = self.get_persist_flag_info()?;
            Self::set_flag_has_local_override_to_file(flag_info_file, &context, false)?;
        }

        write_pb_to_file::<ProtoLocalFlagOverrides>(
            &ProtoLocalFlagOverrides::new(),
            &self.storage_record.local_overrides,
        )?;

        Ok(())
    }

    /// Clean up, it cannot be implemented as the drop trait as it needs to return a Result
    pub(crate) fn remove_persist_files(&mut self) -> Result<(), AconfigdError> {
        debug!(
            "remove all persistent storage files for container {}",
            &self.storage_record.container
        );
        remove_file(&self.storage_record.persist_package_map)?;
        remove_file(&self.storage_record.persist_flag_map)?;
        remove_file(&self.storage_record.persist_flag_val)?;
        remove_file(&self.storage_record.persist_flag_info)?;
        remove_file(&self.storage_record.local_overrides)?;
        if aconfig_flags_rust::enable_aconfig_flag_grouping()
            && self.storage_record.persist_group_pb.exists()
        {
            remove_file(&self.storage_record.persist_group_pb)?;
        }
        Ok(())
    }

    /// get flag snapshot
    pub(crate) fn get_flag_snapshot(
        &mut self,
        package: &str,
        flag: &str,
    ) -> Result<Option<FlagSnapshot>, AconfigdError> {
        let context = self.get_package_flag_context(package, flag)?;
        if !context.flag_exists {
            return Ok(None);
        }

        let attribute = self.get_flag_attribute(&context)?;
        let server_value = self.get_server_flag_value(&context)?;
        let local_value = self.get_local_flag_value(&context)?;
        let boot_value = self.get_boot_flag_value(&context)?;
        let default_value = self.get_default_flag_value(&context)?;

        let (grouped_by, has_group_override, is_group_flag) =
            if aconfig_flags_rust::enable_aconfig_flag_grouping() {
                if let Some(table) = &self.group_mapping_table {
                    let key =
                        FlagKey { package_name: package.to_string(), flag_name: flag.to_string() };
                    let is_group = table.group_to_members.contains_key(&key);
                    let grouped_by = table.member_to_group.get(&key).cloned();
                    let has_group_override =
                        if grouped_by.is_some() { Some(true) } else { Some(false) };
                    (grouped_by, has_group_override, Some(is_group))
                } else {
                    (None, None, None)
                }
            } else {
                (None, None, None)
            };

        Ok(Some(FlagSnapshot {
            container: self.storage_record.container.clone(),
            package: package.to_string(),
            flag: flag.to_string(),
            server_value,
            local_value,
            boot_value,
            default_value,
            is_readwrite: Some(attribute & FlagInfoBit::IsReadWrite as u8 != 0),
            has_server_override: Some(attribute & FlagInfoBit::HasServerOverride as u8 != 0),
            has_local_override: Some(attribute & FlagInfoBit::HasLocalOverride as u8 != 0),
            has_boot_local_override: None, // This is unsupported for get_flag_snapshot.
            has_group_override,
            grouped_by,
            is_group_flag,
        }))
    }

    /// list flags in a package
    pub(crate) fn list_flags_in_package(
        &mut self,
        package: &str,
    ) -> Result<Vec<FlagSnapshot>, AconfigdError> {
        debug!("list all flags in package {}", &package);
        if !self.has_package(package)? {
            return Ok(Vec::new());
        }

        let mut snapshots: Vec<_> = list_flags_with_info(
            &self.storage_record.persist_package_map.display().to_string(),
            &self.storage_record.persist_flag_map.display().to_string(),
            &self.storage_record.persist_flag_val.display().to_string(),
            &self.storage_record.persist_flag_info.display().to_string(),
        )
        .map_err(|errmsg| AconfigdError::FailToListFlagsWithInfo {
            container: self.storage_record.container.clone(),
            errmsg,
        })?
        .into_iter()
        .filter(|f| f.package_name == package)
        .map(|f| FlagSnapshot {
            container: self.storage_record.container.clone(),
            package: f.package_name.clone(),
            flag: f.flag_name.clone(),
            server_value: if f.has_server_override { f.flag_value.clone() } else { String::new() },
            local_value: String::new(),
            boot_value: String::new(),
            default_value: String::new(),
            is_readwrite: Some(f.is_readwrite),
            has_server_override: Some(f.has_server_override),
            has_local_override: Some(f.has_local_override),
            has_boot_local_override: None, // Placeholder; this is mutated and set below.
            has_group_override: None,
            grouped_by: None,
            is_group_flag: None,
        })
        .collect();

        let mut flag_index = HashMap::new();
        for (i, f) in snapshots.iter().enumerate() {
            flag_index.insert(f.package.clone() + "/" + &f.flag, i);
        }

        let mut flags: Vec<_> = list_flags_with_info(
            &self.storage_record.persist_package_map.display().to_string(),
            &self.storage_record.persist_flag_map.display().to_string(),
            &self.storage_record.boot_flag_val.display().to_string(),
            &self.storage_record.boot_flag_info.display().to_string(),
        )
        .map_err(|errmsg| AconfigdError::FailToListFlags {
            container: self.storage_record.container.clone(),
            errmsg,
        })?
        .into_iter()
        .filter(|f| f.package_name == package)
        .collect();

        for f in flags.iter() {
            let full_flag_name = f.package_name.clone() + "/" + &f.flag_name;
            let index =
                flag_index.get(&full_flag_name).ok_or(AconfigdError::InternalError(anyhow!(
                    "Flag {}.{} appears in boot files but not in persist fliles",
                    &f.package_name,
                    &f.flag_name,
                )))?;
            snapshots[*index].boot_value = f.flag_value.clone();
            snapshots[*index].has_boot_local_override = Some(f.has_local_override);
        }

        let flags: Vec<_> = list_flags(
            &self.storage_record.persist_package_map.display().to_string(),
            &self.storage_record.persist_flag_map.display().to_string(),
            &self.storage_record.default_flag_val.display().to_string(),
        )
        .map_err(|errmsg| AconfigdError::FailToListFlags {
            container: self.storage_record.container.clone(),
            errmsg,
        })?
        .into_iter()
        .filter(|f| f.package_name == package)
        .collect();

        for f in flags.iter() {
            let full_flag_name = f.package_name.clone() + "/" + &f.flag_name;
            let index =
                flag_index.get(&full_flag_name).ok_or(AconfigdError::InternalError(anyhow!(
                    "Flag {}.{} appears in default files but not in persist fliles",
                    &f.package_name,
                    &f.flag_name,
                )))?;
            snapshots[*index].default_value = f.flag_value.clone();
        }

        let pb =
            read_pb_from_file::<ProtoLocalFlagOverrides>(&self.storage_record.local_overrides)?;

        for entry in pb.overrides {
            let full_flag_name = entry.package_name().to_string() + "/" + entry.flag_name();
            if let Some(index) = flag_index.get(&full_flag_name) {
                snapshots[*index].local_value = entry.flag_value().to_string();
            }
        }

        if aconfig_flags_rust::enable_aconfig_flag_grouping() {
            if let Some(table) = &self.group_mapping_table {
                for snapshot in snapshots.iter_mut() {
                    let key = FlagKey {
                        package_name: snapshot.package.clone(),
                        flag_name: snapshot.flag.clone(),
                    };
                    snapshot.is_group_flag = Some(table.group_to_members.contains_key(&key));
                    if let Some(group) = table.member_to_group.get(&key) {
                        snapshot.grouped_by = Some(group.clone());
                        snapshot.has_group_override = Some(true);
                    } else {
                        snapshot.grouped_by = None;
                        snapshot.has_group_override = Some(false);
                    }
                }
            }
        }

        Ok(snapshots)
    }

    /// list all flags in a container
    pub(crate) fn list_all_flags(&mut self) -> Result<Vec<FlagSnapshot>, AconfigdError> {
        debug!("list all flags in container {}", &self.storage_record.container);
        let mut snapshots: Vec<_> = list_flags_with_info(
            &self.storage_record.persist_package_map.display().to_string(),
            &self.storage_record.persist_flag_map.display().to_string(),
            &self.storage_record.persist_flag_val.display().to_string(),
            &self.storage_record.persist_flag_info.display().to_string(),
        )
        .map_err(|errmsg| AconfigdError::FailToListFlagsWithInfo {
            container: self.storage_record.container.clone(),
            errmsg,
        })?
        .into_iter()
        .map(|f| FlagSnapshot {
            container: self.storage_record.container.clone(),
            package: f.package_name.clone(),
            flag: f.flag_name.clone(),
            server_value: if f.has_server_override { f.flag_value.clone() } else { String::new() },
            local_value: String::new(),
            boot_value: String::new(),
            default_value: String::new(),
            is_readwrite: Some(f.is_readwrite),
            has_server_override: Some(f.has_server_override),
            has_local_override: Some(f.has_local_override),
            has_boot_local_override: None, // Placeholder value; this is mutated and set below.
            has_group_override: None,
            grouped_by: None,
            is_group_flag: None,
        })
        .collect();

        let mut flag_index = HashMap::new();
        for (i, f) in snapshots.iter().enumerate() {
            flag_index.insert(f.package.clone() + "/" + &f.flag, i);
        }

        let mut flags: Vec<_> = list_flags_with_info(
            &self.storage_record.persist_package_map.display().to_string(),
            &self.storage_record.persist_flag_map.display().to_string(),
            &self.storage_record.boot_flag_val.display().to_string(),
            &self.storage_record.boot_flag_info.display().to_string(),
        )
        .map_err(|errmsg| AconfigdError::FailToListFlags {
            container: self.storage_record.container.clone(),
            errmsg,
        })?
        .into_iter()
        .collect();

        for f in flags.iter() {
            let full_flag_name = f.package_name.clone() + "/" + &f.flag_name;
            let index =
                flag_index.get(&full_flag_name).ok_or(AconfigdError::InternalError(anyhow!(
                    "Flag {}.{} appears in boot files but not in persist fliles",
                    &f.package_name,
                    &f.flag_name,
                )))?;
            snapshots[*index].boot_value = f.flag_value.clone();
            snapshots[*index].has_boot_local_override = Some(f.has_local_override);
        }

        let flags: Vec<_> = list_flags(
            &self.storage_record.persist_package_map.display().to_string(),
            &self.storage_record.persist_flag_map.display().to_string(),
            &self.storage_record.default_flag_val.display().to_string(),
        )
        .map_err(|errmsg| AconfigdError::FailToListFlags {
            container: self.storage_record.container.clone(),
            errmsg,
        })?
        .into_iter()
        .collect();

        for f in flags.iter() {
            let full_flag_name = f.package_name.clone() + "/" + &f.flag_name;
            let index =
                flag_index.get(&full_flag_name).ok_or(AconfigdError::InternalError(anyhow!(
                    "Flag {}.{} appears in default files but not in persist fliles",
                    &f.package_name,
                    &f.flag_name,
                )))?;
            snapshots[*index].default_value = f.flag_value.clone();
        }

        let pb =
            read_pb_from_file::<ProtoLocalFlagOverrides>(&self.storage_record.local_overrides)?;

        for entry in pb.overrides {
            let full_flag_name = entry.package_name().to_string() + "/" + entry.flag_name();
            if let Some(index) = flag_index.get(&full_flag_name) {
                snapshots[*index].local_value = entry.flag_value().to_string();
            }
        }

        if aconfig_flags_rust::enable_aconfig_flag_grouping() {
            if let Some(table) = &self.group_mapping_table {
                for snapshot in snapshots.iter_mut() {
                    let key = FlagKey {
                        package_name: snapshot.package.clone(),
                        flag_name: snapshot.flag.clone(),
                    };
                    snapshot.is_group_flag = Some(table.group_to_members.contains_key(&key));
                    if let Some(group) = table.member_to_group.get(&key) {
                        snapshot.grouped_by = Some(group.clone());
                        snapshot.has_group_override = Some(true);
                    } else {
                        snapshot.grouped_by = None;
                        snapshot.has_group_override = Some(false);
                    }
                }
            }
        }

        Ok(snapshots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{ContainerMock, StorageRootDirMock, has_same_content};
    use crate::utils::get_file_mtime;
    use aconfig_storage_file::StoredFlagType;

    fn create_mock_storage_files(
        container: &ContainerMock,
        root_dir: &StorageRootDirMock,
    ) -> StorageFiles {
        StorageFiles::from_container(
            &container.name,
            &container.package_map,
            &container.flag_map,
            &container.flag_val,
            &container.flag_info,
            &container.flags_pb,
            &root_dir.tmp_dir.path(),
        )
        .unwrap()
    }

    #[test]
    fn test_create_storage_file_from_container() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let storage_files = create_mock_storage_files(&container, &root_dir);

        let mut files_to_digest = vec![
            container.package_map.as_path(),
            container.flag_map.as_path(),
            container.flag_val.as_path(),
            container.flag_info.as_path(),
        ];
        if aconfig_flags_rust::enable_aconfig_flag_grouping() {
            files_to_digest.push(container.flags_pb.as_path());
        }

        let expected_record = StorageRecord {
            version: 1,
            container: String::from("mockup"),
            default_package_map: container.package_map.clone(),
            default_flag_map: container.flag_map.clone(),
            default_flag_val: container.flag_val.clone(),
            default_flag_info: container.flag_info.clone(),
            default_flags_pb: container.flags_pb.clone(),
            persist_package_map: root_dir.maps_dir.join("mockup.package.map"),
            persist_flag_map: root_dir.maps_dir.join("mockup.flag.map"),
            persist_flag_val: root_dir.flags_dir.join("mockup.val"),
            persist_flag_info: root_dir.flags_dir.join("mockup.info"),
            persist_group_pb: root_dir.maps_dir.join("mockup.group.pb"),
            local_overrides: root_dir.flags_dir.join("mockup_local_overrides.pb"),
            boot_flag_val: root_dir.boot_dir.join("mockup.val"),
            boot_flag_info: root_dir.boot_dir.join("mockup.info"),
            digest: get_files_digest(&files_to_digest[..]).unwrap(),
        };

        let expected_storage_files = StorageFiles {
            storage_record: expected_record,
            package_map: None,
            flag_map: None,
            flag_val: None,
            boot_flag_val: None,
            boot_flag_info: None,
            persist_flag_val: None,
            persist_flag_info: None,
            mutable_boot_flag_val: None,
            mutable_boot_flag_info: None,
            group_mapping_table: None,
        };

        assert_eq!(storage_files, expected_storage_files);

        assert!(has_same_content(
            &container.package_map,
            &storage_files.storage_record.persist_package_map
        ));
        assert!(has_same_content(
            &container.flag_map,
            &storage_files.storage_record.persist_flag_map
        ));
        assert!(has_same_content(
            &container.flag_val,
            &storage_files.storage_record.persist_flag_val
        ));
        assert!(has_same_content(
            &container.flag_info,
            &storage_files.storage_record.persist_flag_info
        ));
        assert!(has_same_content(&container.flag_val, &storage_files.storage_record.boot_flag_val));
        assert!(has_same_content(
            &container.flag_info,
            &storage_files.storage_record.boot_flag_info
        ));
        assert!(storage_files.storage_record.local_overrides.exists());
    }

    #[test]
    fn test_create_storage_file_from_pb() {
        let root_dir = StorageRootDirMock::new();
        let container = ContainerMock::new();

        let persist_package_map = root_dir.maps_dir.join("mockup.package.map");
        let persist_flag_map = root_dir.maps_dir.join("mockup.flag.map");
        let persist_flag_val = root_dir.flags_dir.join("mockup.val");
        let persist_flag_info = root_dir.flags_dir.join("mockup.info");
        copy_file(&container.package_map, &persist_package_map, 0o444, false).unwrap();
        copy_file(&container.flag_map, &persist_flag_map, 0o444, false).unwrap();
        copy_file(&container.flag_val, &persist_flag_val, 0o644, false).unwrap();
        copy_file(&container.flag_info, &persist_flag_info, 0o644, false).unwrap();

        let mut pb = ProtoPersistStorageRecord::new();
        pb.set_version(123);
        pb.set_container("mockup".to_string());
        pb.set_package_map(container.package_map.display().to_string());
        pb.set_flag_map(container.flag_map.display().to_string());
        pb.set_flag_val(container.flag_val.display().to_string());
        pb.set_flag_info(container.flag_info.display().to_string());
        pb.set_flags_pb(container.flags_pb.display().to_string());
        pb.set_digest(String::from("abc"));

        let storage_files = StorageFiles::from_pb(&pb, &root_dir.tmp_dir.path()).unwrap();

        let expected_record = StorageRecord {
            version: 123,
            container: String::from("mockup"),
            default_package_map: container.package_map.clone(),
            default_flag_map: container.flag_map.clone(),
            default_flag_val: container.flag_val.clone(),
            default_flag_info: container.flag_info.clone(),
            default_flags_pb: container.flags_pb.clone(),
            persist_package_map: root_dir.maps_dir.join("mockup.package.map"),
            persist_flag_map: root_dir.maps_dir.join("mockup.flag.map"),
            persist_flag_val: root_dir.flags_dir.join("mockup.val"),
            persist_flag_info: root_dir.flags_dir.join("mockup.info"),
            persist_group_pb: root_dir.maps_dir.join("mockup.group.pb"),
            local_overrides: root_dir.flags_dir.join("mockup_local_overrides.pb"),
            boot_flag_val: root_dir.boot_dir.join("mockup.val"),
            boot_flag_info: root_dir.boot_dir.join("mockup.info"),
            digest: String::from("abc"),
        };

        let expected_storage_files = StorageFiles {
            storage_record: expected_record,
            package_map: None,
            flag_map: None,
            flag_val: None,
            boot_flag_val: None,
            boot_flag_info: None,
            persist_flag_val: None,
            persist_flag_info: None,
            mutable_boot_flag_val: None,
            mutable_boot_flag_info: None,
            group_mapping_table: None,
        };

        assert_eq!(storage_files, expected_storage_files);
    }

    #[test]
    fn test_get_package_flag_context() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);

        let mut context = PackageFlagContext {
            package: String::from("not_exist"),
            flag: String::new(),
            package_exists: false,
            flag_exists: false,
            value_type: FlagValueType::Boolean,
            flag_index: 0,
        };
        let mut actual_context = storage_files.get_package_flag_context("not_exist", "").unwrap();
        assert_eq!(context, actual_context);

        context.package = String::from("com.android.aconfig.storage.test_1");
        context.package_exists = true;
        actual_context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "")
            .unwrap();
        assert_eq!(context, actual_context);

        context.flag = String::from("not_exist");
        actual_context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "not_exist")
            .unwrap();
        assert_eq!(context, actual_context);

        context.flag = String::from("enabled_rw");
        context.flag_exists = true;
        context.flag_index = 2;
        actual_context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        assert_eq!(context, actual_context);

        context.package = String::from("com.android.aconfig.storage.test_2");
        context.flag = String::from("disabled_rw");
        context.flag_index = 3;
        actual_context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_2", "disabled_rw")
            .unwrap();
        assert_eq!(context, actual_context);
    }

    #[test]
    fn test_has_package() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        assert!(!storage_files.has_package("not_exist").unwrap());
        assert!(storage_files.has_package("com.android.aconfig.storage.test_1").unwrap());
    }

    #[test]
    fn test_get_flag_attribute() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        let mut context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "not_exist")
            .unwrap();
        assert!(storage_files.get_flag_attribute(&context).is_err());

        context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        let attribute = storage_files.get_flag_attribute(&context).unwrap();
        assert!(attribute & (FlagInfoBit::IsReadWrite as u8) != 0);
        assert!(attribute & (FlagInfoBit::HasServerOverride as u8) == 0);
        assert!(attribute & (FlagInfoBit::HasLocalOverride as u8) == 0);
    }

    #[test]
    fn test_get_boot_flag_attribute() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        let mut context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "not_exist")
            .unwrap();
        assert!(storage_files.get_flag_attribute(&context).is_err());

        context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        let attribute = storage_files.get_boot_flag_attribute(&context).unwrap();
        assert!(attribute & (FlagInfoBit::IsReadWrite as u8) != 0);
        assert!(attribute & (FlagInfoBit::HasServerOverride as u8) == 0);
        assert!(attribute & (FlagInfoBit::HasLocalOverride as u8) == 0);
    }

    #[test]
    fn test_get_server_flag_value() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        let context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();

        assert_eq!(&storage_files.get_server_flag_value(&context).unwrap(), "");
        storage_files.stage_server_override(&context, "false").unwrap();
        assert_eq!(&storage_files.get_server_flag_value(&context).unwrap(), "false");
        storage_files.stage_server_override(&context, "true").unwrap();
        assert_eq!(&storage_files.get_server_flag_value(&context).unwrap(), "true");
    }

    #[test]
    fn test_get_boot_flag_value() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        let mut context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        assert_eq!(storage_files.get_boot_flag_value(&context).unwrap(), "true");
        context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_2", "disabled_rw")
            .unwrap();
        assert_eq!(storage_files.get_boot_flag_value(&context).unwrap(), "false");
    }

    #[test]
    fn test_get_default_flag_value() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        let mut context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        assert_eq!(storage_files.get_default_flag_value(&context).unwrap(), "true");
        context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_2", "disabled_rw")
            .unwrap();
        assert_eq!(storage_files.get_default_flag_value(&context).unwrap(), "false");
    }

    #[test]
    fn test_get_local_flag_value() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        let context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        assert_eq!(&storage_files.get_local_flag_value(&context).unwrap(), "");
        storage_files.stage_local_override(&context, "false").unwrap();
        assert_eq!(&storage_files.get_local_flag_value(&context).unwrap(), "false");
        storage_files.stage_local_override(&context, "true").unwrap();
        assert_eq!(&storage_files.get_local_flag_value(&context).unwrap(), "true");
    }

    #[test]
    fn test_stage_server_override() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        let context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        storage_files.stage_server_override(&context, "false").unwrap();
        assert_eq!(&storage_files.get_server_flag_value(&context).unwrap(), "false");
        let attribute = storage_files.get_flag_attribute(&context).unwrap();
        assert!(attribute & (FlagInfoBit::HasServerOverride as u8) != 0);

        let val_metadata = std::fs::metadata(&storage_files.storage_record.boot_flag_val).unwrap();
        let info_metadata =
            std::fs::metadata(&storage_files.storage_record.boot_flag_info).unwrap();
        let val_mtime = val_metadata.modified().unwrap();
        let info_mtime = info_metadata.modified().unwrap();
        storage_files.stage_server_override(&context, "false").unwrap();
        let val_metadata = std::fs::metadata(&storage_files.storage_record.boot_flag_val).unwrap();
        let info_metadata =
            std::fs::metadata(&storage_files.storage_record.boot_flag_info).unwrap();
        assert_eq!(val_mtime, val_metadata.modified().unwrap());
        assert_eq!(info_mtime, info_metadata.modified().unwrap());
    }

    #[test]
    fn test_stage_local_override() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        let context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        storage_files.stage_local_override(&context, "false").unwrap();
        assert_eq!(&storage_files.get_local_flag_value(&context).unwrap(), "false");
        let attribute = storage_files.get_flag_attribute(&context).unwrap();
        assert!(attribute & (FlagInfoBit::HasLocalOverride as u8) != 0);

        storage_files.stage_local_override(&context, "true").unwrap();
        assert_eq!(&storage_files.get_local_flag_value(&context).unwrap(), "true");
        let attribute = storage_files.get_flag_attribute(&context).unwrap();
        assert!(attribute & (FlagInfoBit::HasLocalOverride as u8) != 0);

        let val_metadata =
            std::fs::metadata(&storage_files.storage_record.local_overrides).unwrap();
        let info_metadata =
            std::fs::metadata(&storage_files.storage_record.boot_flag_info).unwrap();
        let val_mtime = val_metadata.modified().unwrap();
        let info_mtime = info_metadata.modified().unwrap();
        storage_files.stage_local_override(&context, "true").unwrap();
        let val_metadata =
            std::fs::metadata(&storage_files.storage_record.local_overrides).unwrap();
        let info_metadata =
            std::fs::metadata(&storage_files.storage_record.boot_flag_info).unwrap();
        assert_eq!(val_mtime, val_metadata.modified().unwrap());
        assert_eq!(info_mtime, info_metadata.modified().unwrap());
    }

    #[test]
    fn test_stage_and_apply_local_override() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        let context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        storage_files.stage_and_apply_local_override(&context, "false").unwrap();
        assert_eq!(&storage_files.get_local_flag_value(&context).unwrap(), "false");
        assert_eq!(&storage_files.get_boot_flag_value(&context).unwrap(), "false");
        let attribute = storage_files.get_flag_attribute(&context).unwrap();
        assert!(attribute & (FlagInfoBit::HasLocalOverride as u8) != 0);
    }

    #[test]
    fn test_stage_and_apply_local_override_for_group_flag() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);

        let group_key = FlagKey {
            package_name: "com.android.aconfig.storage.test_1".to_string(),
            flag_name: "enabled_rw".to_string(),
        };
        let member_key = FlagKey {
            package_name: "com.android.aconfig.storage.test_2".to_string(),
            flag_name: "disabled_rw".to_string(),
        };

        let mut group_table = GroupMappingTable::default();
        group_table.add_mapping(member_key.clone(), group_key.clone());
        storage_files.group_mapping_table = Some(group_table);

        let group_context = storage_files
            .get_package_flag_context(&group_key.package_name, &group_key.flag_name)
            .unwrap();
        let member_context = storage_files
            .get_package_flag_context(&member_key.package_name, &member_key.flag_name)
            .unwrap();

        storage_files.stage_and_apply_local_override(&group_context, "false").unwrap();

        if aconfig_flags_rust::enable_aconfig_flag_grouping() {
            assert_eq!(&storage_files.get_boot_flag_value(&member_context).unwrap(), "false");
        }
    }

    #[test]
    fn test_apply_all_staged_overrides() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);

        let context_one = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        storage_files.stage_server_override(&context_one, "false").unwrap();

        let context_two = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_2", "disabled_rw")
            .unwrap();
        storage_files.stage_server_override(&context_two, "false").unwrap();
        storage_files.stage_local_override(&context_two, "true").unwrap();

        storage_files.apply_all_staged_overrides(false).unwrap();

        assert!(storage_files.storage_record.boot_flag_val.exists());
        assert!(storage_files.storage_record.boot_flag_info.exists());

        assert_eq!(storage_files.get_boot_flag_value(&context_one).unwrap(), "false");
        assert_eq!(storage_files.get_boot_flag_value(&context_two).unwrap(), "true");

        // reuse boot file case 1: reuse
        let boot_val_mtime = get_file_mtime(&storage_files.storage_record.boot_flag_val).unwrap();
        let boot_info_mtime = get_file_mtime(&storage_files.storage_record.boot_flag_info).unwrap();
        storage_files.apply_all_staged_overrides(false).unwrap();
        assert_eq!(
            boot_val_mtime,
            get_file_mtime(&storage_files.storage_record.boot_flag_val).unwrap()
        );
        assert_eq!(
            boot_info_mtime,
            get_file_mtime(&storage_files.storage_record.boot_flag_info).unwrap()
        );

        // reuse boot file case 2: persist file is newer, do not reuse
        let f = std::fs::File::open(&storage_files.storage_record.persist_flag_val).unwrap();
        f.set_modified(std::time::SystemTime::now()).unwrap();
        storage_files.apply_all_staged_overrides(false).unwrap();
        let new_boot_val_mtime =
            get_file_mtime(&storage_files.storage_record.boot_flag_val).unwrap();
        let new_boot_info_mtime =
            get_file_mtime(&storage_files.storage_record.boot_flag_info).unwrap();
        assert!(new_boot_val_mtime > boot_val_mtime);
        assert!(new_boot_info_mtime > boot_info_mtime);

        // reuse boot file case 3: no boot file
        remove_file(&storage_files.storage_record.boot_flag_val).unwrap();
        storage_files.apply_all_staged_overrides(false).unwrap();
        assert!(
            get_file_mtime(&storage_files.storage_record.boot_flag_val).unwrap()
                > new_boot_val_mtime
        );
        assert!(
            get_file_mtime(&storage_files.storage_record.boot_flag_info).unwrap()
                > new_boot_info_mtime
        );
    }

    #[test]
    fn test_get_all_server_overrides() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        let mut context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        storage_files.stage_server_override(&context, "false").unwrap();
        context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_2", "disabled_rw")
            .unwrap();
        storage_files.stage_server_override(&context, "true").unwrap();
        let server_overrides = storage_files.get_all_server_overrides().unwrap();
        assert_eq!(server_overrides.len(), 2);
        assert_eq!(
            server_overrides[0],
            FlagValueSummary {
                package_name: "com.android.aconfig.storage.test_1".to_string(),
                flag_name: "enabled_rw".to_string(),
                flag_value: "false".to_string(),
                value_type: StoredFlagType::ReadWriteBoolean,
            }
        );
        assert_eq!(
            server_overrides[1],
            FlagValueSummary {
                package_name: "com.android.aconfig.storage.test_2".to_string(),
                flag_name: "disabled_rw".to_string(),
                flag_value: "true".to_string(),
                value_type: StoredFlagType::ReadWriteBoolean,
            }
        );
    }

    #[test]
    fn test_get_all_local_overrides() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);

        let context_one = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        storage_files.stage_local_override(&context_one, "false").unwrap();

        let context_two = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_2", "disabled_rw")
            .unwrap();
        storage_files.stage_local_override(&context_two, "false").unwrap();

        let local_overrides = storage_files.get_all_local_overrides().unwrap();
        assert_eq!(local_overrides.len(), 2);

        let mut override_proto = ProtoFlagOverride::new();
        override_proto.set_package_name("com.android.aconfig.storage.test_1".to_string());
        override_proto.set_flag_name("enabled_rw".to_string());
        override_proto.set_flag_value("false".to_string());
        assert_eq!(local_overrides[0], override_proto);

        override_proto.set_package_name("com.android.aconfig.storage.test_2".to_string());
        override_proto.set_flag_name("disabled_rw".to_string());
        assert_eq!(local_overrides[1], override_proto);
    }

    #[test]
    fn test_remove_local_override() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        let context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();

        // test remove local override without immediate effect on boot
        assert!(storage_files.remove_local_override(&context, false).is_err());
        storage_files.stage_local_override(&context, "false").unwrap();
        storage_files.remove_local_override(&context, false).unwrap();
        assert_eq!(&storage_files.get_local_flag_value(&context).unwrap(), "");
        let attribute = storage_files.get_flag_attribute(&context).unwrap();
        assert!(attribute & (FlagInfoBit::HasLocalOverride as u8) == 0);

        // test remove local override with immediate effect on boot
        storage_files.stage_and_apply_local_override(&context, "false").unwrap();
        storage_files.remove_local_override(&context, true).unwrap();
        assert_eq!(&storage_files.get_local_flag_value(&context).unwrap(), "");
        let attribute = storage_files.get_flag_attribute(&context).unwrap();
        assert!(attribute & (FlagInfoBit::HasLocalOverride as u8) == 0);
        assert_eq!(&storage_files.get_boot_flag_value(&context).unwrap(), "true");
        let attribute = storage_files.get_boot_flag_attribute(&context).unwrap();
        assert!(attribute & (FlagInfoBit::HasLocalOverride as u8) == 0);
    }

    #[test]
    fn test_remove_all_local_overrides() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);

        let context_one = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        storage_files.stage_local_override(&context_one, "false").unwrap();

        let context_two = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_2", "disabled_rw")
            .unwrap();
        storage_files.stage_local_override(&context_two, "false").unwrap();

        let mut pb = read_pb_from_file::<ProtoLocalFlagOverrides>(
            &storage_files.storage_record.local_overrides,
        )
        .unwrap();
        assert_eq!(pb.overrides.len(), 2);

        storage_files.remove_all_local_overrides().unwrap();

        assert_eq!(&storage_files.get_local_flag_value(&context_one).unwrap(), "");
        let mut attribute = storage_files.get_flag_attribute(&context_one).unwrap();
        assert!(attribute & (FlagInfoBit::HasLocalOverride as u8) == 0);

        assert_eq!(&storage_files.get_local_flag_value(&context_two).unwrap(), "");
        attribute = storage_files.get_flag_attribute(&context_one).unwrap();
        assert!(attribute & (FlagInfoBit::HasLocalOverride as u8) == 0);

        pb = read_pb_from_file::<ProtoLocalFlagOverrides>(
            &storage_files.storage_record.local_overrides,
        )
        .unwrap();
        assert_eq!(pb.overrides.len(), 0);
    }

    #[test]
    fn test_remove_persist_files() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);
        write_pb_to_file::<ProtoLocalFlagOverrides>(
            &ProtoLocalFlagOverrides::new(),
            &storage_files.storage_record.local_overrides,
        )
        .unwrap();
        if aconfig_flags_rust::enable_aconfig_flag_grouping() {
            write_pb_to_file::<aconfigd_protos::ProtoGroupMapping>(
                &aconfigd_protos::ProtoGroupMapping::new(),
                &storage_files.storage_record.persist_group_pb,
            )
            .unwrap();
            assert!(storage_files.storage_record.persist_group_pb.exists());
        }
        assert!(storage_files.storage_record.persist_package_map.exists());
        assert!(storage_files.storage_record.persist_flag_map.exists());
        assert!(storage_files.storage_record.persist_flag_val.exists());
        assert!(storage_files.storage_record.persist_flag_info.exists());
        assert!(storage_files.storage_record.local_overrides.exists());

        storage_files.remove_persist_files().unwrap();
        assert!(!storage_files.storage_record.persist_package_map.exists());
        assert!(!storage_files.storage_record.persist_flag_map.exists());
        assert!(!storage_files.storage_record.persist_flag_val.exists());
        assert!(!storage_files.storage_record.persist_flag_info.exists());
        assert!(!storage_files.storage_record.local_overrides.exists());
        if aconfig_flags_rust::enable_aconfig_flag_grouping() {
            assert!(!storage_files.storage_record.persist_group_pb.exists());
        }
    }

    #[test]
    fn test_get_flag_snapshot() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);

        let mut flag = storage_files
            .get_flag_snapshot("com.android.aconfig.storage.test_1", "not_exist")
            .unwrap();
        assert_eq!(flag, None);

        let context = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "disabled_rw")
            .unwrap();
        storage_files.stage_server_override(&context, "false").unwrap();
        storage_files.stage_local_override(&context, "true").unwrap();
        storage_files.apply_all_staged_overrides(false).unwrap();

        flag = storage_files
            .get_flag_snapshot("com.android.aconfig.storage.test_1", "disabled_rw")
            .unwrap();

        let expected_flag = FlagSnapshot {
            container: String::from("mockup"),
            package: String::from("com.android.aconfig.storage.test_1"),
            flag: String::from("disabled_rw"),
            server_value: String::from("false"),
            local_value: String::from("true"),
            boot_value: String::from("true"),
            default_value: String::from("false"),
            is_readwrite: Some(true),
            has_server_override: Some(true),
            has_local_override: Some(true),
            has_boot_local_override: None,
            has_group_override: None,
            grouped_by: None,
            is_group_flag: None,
        };

        assert_eq!(flag, Some(expected_flag));
    }

    #[test]
    fn test_list_flags_in_package() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);

        let context_one = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        storage_files.stage_server_override(&context_one, "false").unwrap();
        let context_two = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "disabled_rw")
            .unwrap();
        storage_files.stage_server_override(&context_two, "false").unwrap();
        storage_files.stage_local_override(&context_two, "true").unwrap();
        storage_files.apply_all_staged_overrides(false).unwrap();

        let flags =
            storage_files.list_flags_in_package("com.android.aconfig.storage.test_1").unwrap();

        let mut flag = FlagSnapshot {
            container: String::from("mockup"),
            package: String::from("com.android.aconfig.storage.test_1"),
            flag: String::from("disabled_rw"),
            server_value: String::from("false"),
            local_value: String::from("true"),
            boot_value: String::from("true"),
            default_value: String::from("false"),
            is_readwrite: Some(true),
            has_server_override: Some(true),
            has_local_override: Some(true),
            has_boot_local_override: Some(true),
            has_group_override: None,
            grouped_by: None,
            is_group_flag: None,
        };
        assert_eq!(flags[0], flag);

        flag = FlagSnapshot {
            container: String::from("mockup"),
            package: String::from("com.android.aconfig.storage.test_1"),
            flag: String::from("enabled_ro"),
            server_value: String::new(),
            local_value: String::new(),
            boot_value: String::from("true"),
            default_value: String::from("true"),
            is_readwrite: Some(false),
            has_server_override: Some(false),
            has_local_override: Some(false),
            has_boot_local_override: Some(false),
            has_group_override: None,
            grouped_by: None,
            is_group_flag: None,
        };
        assert_eq!(flags[1], flag);

        flag = FlagSnapshot {
            container: String::from("mockup"),
            package: String::from("com.android.aconfig.storage.test_1"),
            flag: String::from("enabled_rw"),
            server_value: String::from("false"),
            local_value: String::new(),
            boot_value: String::from("false"),
            default_value: String::from("true"),
            is_readwrite: Some(true),
            has_server_override: Some(true),
            has_local_override: Some(false),
            has_boot_local_override: Some(false),
            has_group_override: None,
            grouped_by: None,
            is_group_flag: None,
        };
        assert_eq!(flags[2], flag);
    }

    #[test]
    fn test_list_all_flags() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);

        let context_one = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_1", "enabled_rw")
            .unwrap();
        storage_files.stage_server_override(&context_one, "false").unwrap();
        let context_two = storage_files
            .get_package_flag_context("com.android.aconfig.storage.test_2", "disabled_rw")
            .unwrap();
        storage_files.stage_server_override(&context_two, "false").unwrap();
        storage_files.stage_local_override(&context_two, "true").unwrap();
        storage_files.apply_all_staged_overrides(false).unwrap();

        let flags = storage_files.list_all_flags().unwrap();
        assert_eq!(flags.len(), 8);

        let mut flag = FlagSnapshot {
            container: String::from("mockup"),
            package: String::from("com.android.aconfig.storage.test_1"),
            flag: String::from("enabled_rw"),
            server_value: String::from("false"),
            local_value: String::new(),
            boot_value: String::from("false"),
            default_value: String::from("true"),
            is_readwrite: Some(true),
            has_server_override: Some(true),
            has_local_override: Some(false),
            has_boot_local_override: Some(false),
            has_group_override: None,
            grouped_by: None,
            is_group_flag: None,
        };
        assert_eq!(flags[2], flag);

        flag = FlagSnapshot {
            container: String::from("mockup"),
            package: String::from("com.android.aconfig.storage.test_2"),
            flag: String::from("disabled_rw"),
            server_value: String::from("false"),
            local_value: String::from("true"),
            boot_value: String::from("true"),
            default_value: String::from("false"),
            is_readwrite: Some(true),
            has_server_override: Some(true),
            has_local_override: Some(true),
            has_boot_local_override: Some(true),
            has_group_override: None,
            grouped_by: None,
            is_group_flag: None,
        };
        assert_eq!(flags[3], flag);
    }

    #[test]
    fn test_extract_group_mappings_from_flags_pb() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let flags_pb_path = tmp_dir.path().join("aconfig_flags.pb");

        let mut parsed_flags = aconfig_protos::ProtoParsedFlags::new();
        let mut flag1 = aconfig_protos::ProtoParsedFlag::new();
        flag1.set_package("com.example.package".to_string());
        flag1.set_name("member_flag".to_string());

        let mut group_info = aconfig_protos::ProtoGroupInfo::new();
        let mut group_ref = aconfig_protos::ProtoFlagReference::new();
        group_ref.set_package("com.example.group".to_string());
        group_ref.set_name("group_flag".to_string());
        group_info.group = protobuf::MessageField::some(group_ref);
        group_info.set_is_group_activated(true);
        flag1.group_info = protobuf::MessageField::some(group_info);

        parsed_flags.parsed_flag.push(flag1);
        write_pb_to_file(&parsed_flags, &flags_pb_path).unwrap();

        let table = StorageFiles::extract_group_mappings_from_flags_pb(&flags_pb_path).unwrap();
        let member_key = FlagKey {
            package_name: "com.example.package".to_string(),
            flag_name: "member_flag".to_string(),
        };
        let group_key = FlagKey {
            package_name: "com.example.group".to_string(),
            flag_name: "group_flag".to_string(),
        };
        assert_eq!(table.member_to_group.get(&member_key), Some(&group_key));
    }

    #[test]
    fn test_get_or_create_group_mapping_cache() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let flags_pb_path = tmp_dir.path().join("aconfig_flags.pb");
        let group_pb_cache_path = tmp_dir.path().join("mockup.group.pb");

        let mut parsed_flags = aconfig_protos::ProtoParsedFlags::new();
        let mut flag1 = aconfig_protos::ProtoParsedFlag::new();
        flag1.set_package("com.example.package".to_string());
        flag1.set_name("member_flag".to_string());

        let mut group_info = aconfig_protos::ProtoGroupInfo::new();
        let mut group_ref = aconfig_protos::ProtoFlagReference::new();
        group_ref.set_package("com.example.group".to_string());
        group_ref.set_name("group_flag".to_string());
        group_info.group = protobuf::MessageField::some(group_ref);
        group_info.set_is_group_activated(true);
        flag1.group_info = protobuf::MessageField::some(group_info);

        parsed_flags.parsed_flag.push(flag1);
        write_pb_to_file(&parsed_flags, &flags_pb_path).unwrap();

        let table =
            StorageFiles::get_or_create_group_mapping_cache(&flags_pb_path, &group_pb_cache_path)
                .unwrap();

        let member_key = FlagKey {
            package_name: "com.example.package".to_string(),
            flag_name: "member_flag".to_string(),
        };
        let group_key = FlagKey {
            package_name: "com.example.group".to_string(),
            flag_name: "group_flag".to_string(),
        };
        assert_eq!(table.member_to_group.get(&member_key), Some(&group_key));
        assert!(group_pb_cache_path.exists());

        // Verify cache deserialization on subsequent read
        let cached_table =
            StorageFiles::get_or_create_group_mapping_cache(&flags_pb_path, &group_pb_cache_path)
                .unwrap();
        assert_eq!(cached_table.member_to_group.get(&member_key), Some(&group_key));
    }

    #[test]
    fn test_lazy_get_group_mapping_table() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);

        // Initially None before calling get_group_mapping_table
        assert!(storage_files.group_mapping_table.is_none());

        let table = storage_files.get_group_mapping_table().unwrap();
        if aconfig_flags_rust::enable_aconfig_flag_grouping() {
            assert!(table.is_some());
            assert!(storage_files.group_mapping_table.is_some());
        } else {
            assert!(table.is_none());
        }
    }

    #[test]
    fn test_create_and_cache_container_group_pb_on_device() {
        if !aconfig_flags_rust::enable_aconfig_flag_grouping() {
            return;
        }
        let maps_dir = Path::new("/metadata/aconfig/maps");
        if !maps_dir.exists() {
            return;
        }

        // Test system partition
        let system_flags_pb = Path::new("/system/etc/aconfig_flags.pb");
        let system_group_pb = Path::new("/metadata/aconfig/maps/system.group.pb");
        if system_flags_pb.exists() {
            let table =
                StorageFiles::get_or_create_group_mapping_cache(system_flags_pb, system_group_pb)
                    .unwrap();
            assert!(system_group_pb.exists());
            let cached_table =
                StorageFiles::get_or_create_group_mapping_cache(system_flags_pb, system_group_pb)
                    .unwrap();
            assert_eq!(table.member_to_group.len(), cached_table.member_to_group.len());
        }

        // Test all apex and partition containers
        if let Ok(entries) = std::fs::read_dir(maps_dir) {
            for entry in entries.flatten() {
                let file_name = entry.file_name().to_string_lossy().to_string();
                if let Some(container) = file_name.strip_suffix(".package.map") {
                    let group_pb = maps_dir.join(format!("{}.group.pb", container));
                    let possible_flags_pb = vec![
                        PathBuf::from(format!("/apex/{}/etc/aconfig_flags.pb", container)),
                        PathBuf::from(format!("/{}/etc/aconfig_flags.pb", container)),
                    ];
                    for flags_pb in possible_flags_pb {
                        if flags_pb.exists() {
                            let table = StorageFiles::get_or_create_group_mapping_cache(
                                &flags_pb, &group_pb,
                            )
                            .unwrap();
                            assert!(group_pb.exists());
                            let cached = StorageFiles::get_or_create_group_mapping_cache(
                                &flags_pb, &group_pb,
                            )
                            .unwrap();
                            assert_eq!(table.member_to_group.len(), cached.member_to_group.len());
                            break;
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_apply_grouping_overrides() {
        let container = ContainerMock::new();
        let root_dir = StorageRootDirMock::new();
        let mut storage_files = create_mock_storage_files(&container, &root_dir);

        let mut group_table = GroupMappingTable::new();
        let group_key = FlagKey {
            package_name: "com.android.aconfig.storage.test_1".to_string(),
            flag_name: "enabled_ro".to_string(),
        };
        let member_key = FlagKey {
            package_name: "com.android.aconfig.storage.test_1".to_string(),
            flag_name: "disabled_ro".to_string(),
        };
        group_table.add_mapping(member_key.clone(), group_key.clone());

        storage_files.apply_grouping_overrides(&group_table).unwrap();
        if aconfig_flags_rust::enable_aconfig_flag_grouping() {
            let member_ctx = storage_files
                .get_package_flag_context(&member_key.package_name, &member_key.flag_name)
                .unwrap();
            let member_val = storage_files.get_boot_flag_value(&member_ctx).unwrap();
            let group_ctx = storage_files
                .get_package_flag_context(&group_key.package_name, &group_key.flag_name)
                .unwrap();
            let group_val = storage_files.get_boot_flag_value(&group_ctx).unwrap();
            assert_eq!(member_val, group_val);
        }
    }
}
