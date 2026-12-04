use serde_json::Value;

/// Stable, intentionally small projection of QEMU's version-dependent BlockInfo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockDevice {
    pub device: Option<String>,
    pub qdev: Option<String>,
    pub node_name: Option<String>,
    pub file: Option<String>,
}

fn string_at<'a>(value: &'a Value, paths: &[&[&str]]) -> Option<&'a str> {
    paths.iter().find_map(|path| {
        let mut current = value;
        for key in *path {
            current = current.get(*key)?;
        }
        current.as_str()
    })
}

/// Parse a complete QMP query-block response. Missing optional fields remain
/// unknown; malformed top-level responses are errors, never empty inventories.
pub fn parse_query_block(response: &Value) -> Result<Vec<BlockDevice>, String> {
    let entries = response
        .get("return")
        .and_then(Value::as_array)
        .ok_or_else(|| "QMP query-block response has no return array".to_owned())?;
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            if !entry.is_object() {
                return Err(format!("query-block entry {index} is not an object"));
            }
            Ok(BlockDevice {
                device: string_at(entry, &[&["device"]]).map(str::to_owned),
                qdev: string_at(entry, &[&["qdev"]]).map(str::to_owned),
                node_name: string_at(
                    entry,
                    &[&["inserted", "node-name"], &["inserted", "node_name"]],
                )
                .map(str::to_owned),
                file: string_at(
                    entry,
                    &[&["inserted", "file"], &["inserted", "image", "filename"]],
                )
                .map(str::to_owned),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_documented_query_block_shape() {
        let response = json!({"return":[
            {"device":"virtio0","qdev":"disk-boot","inserted":{
                "drv":"qcow2","file":"/var/lib/vm/boot.qcow2",
                "node-name":"boot-node","image":{"filename":"/var/lib/vm/boot.qcow2"}
            }},
            {"device":"virtio1","qdev":"data01","inserted":{
                "drv":"qcow2","file":"/var/lib/vm/data.qcow2"
            }}
        ]});
        let parsed = parse_query_block(&response).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].qdev.as_deref(), Some("disk-boot"));
        assert_eq!(parsed[0].node_name.as_deref(), Some("boot-node"));
        assert_eq!(parsed[0].file.as_deref(), Some("/var/lib/vm/boot.qcow2"));
        assert_eq!(parsed[1].device.as_deref(), Some("virtio1"));
        assert_eq!(parsed[1].file.as_deref(), Some("/var/lib/vm/data.qcow2"));
    }

    #[test]
    fn supports_empty_drive_and_missing_optional_fields() {
        let parsed = parse_query_block(&json!({"return":[
            {"device":"ide1-cd0","qdev":"/machine/unattached/device[23]","removable":true}
        ]}))
        .unwrap();
        assert_eq!(parsed[0].file, None);
        assert_eq!(parsed[0].node_name, None);
    }

    #[test]
    fn rejects_missing_or_malformed_inventory() {
        assert!(parse_query_block(&json!({})).is_err());
        assert!(parse_query_block(&json!({"return":{}})).is_err());
        assert!(parse_query_block(&json!({"return":[null]})).is_err());
    }

    #[test]
    fn accepts_empty_inventory_as_a_valid_empty_array() {
        assert!(parse_query_block(&json!({"return":[]})).unwrap().is_empty());
    }
}
