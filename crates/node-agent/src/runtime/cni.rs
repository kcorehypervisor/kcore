use std::path::Path;

use tonic::Status;

pub fn kcore_bridge_name(net: &str) -> String {
    if net.starts_with("kbr-") || net.starts_with("kb-") {
        return net.to_string();
    }
    let full = format!("kbr-{net}");
    if full.len() <= 15 {
        full
    } else {
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, net.as_bytes());
        let mut hex = String::with_capacity(8);
        for b in &digest.as_ref()[..4] {
            hex.push_str(&format!("{b:02x}"));
        }
        format!("kb-{hex}")
    }
}

#[allow(clippy::result_large_err)]
pub fn ensure_bridge_backed_network(network: &str) -> Result<(), Status> {
    let net = network.trim();
    if net.is_empty() || net == "bridge" || net == "host" || net == "none" || net == "default" {
        return Ok(());
    }
    let bridge_name = kcore_bridge_name(net);
    let bridge_path = format!("/sys/class/net/{bridge_name}");
    if Path::new(&bridge_path).exists() {
        Ok(())
    } else {
        Err(Status::failed_precondition(format!(
            "network '{net}' is not available on host bridge '{bridge_name}'"
        )))
    }
}
