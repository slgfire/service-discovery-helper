//! Strict Ethernet/IPv4/UDP broadcast frame validation and optional rewrite.
//! Pure core: no I/O, no unsafe, no dependencies.

const ETH_LEN: usize = 14;
const UDP_LEN: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    WireLengthMismatch,
    TooShortEthernet,
    NotBroadcastMac,
    NotIpv4EtherType,
    TooShortIp,
    BadIpVersion,
    BadIhl,
    BadTotalLength,
    NotUdp,
    FragmentedOrReservedFlag,
    BadUdpLength,
}

#[derive(Debug, Clone, Copy)]
pub struct ValidatedPacket<'a> {
    frame: &'a [u8],
    ihl: usize, // IPv4 header length in bytes
}

pub fn validate(frame: &[u8], wire_len: u32) -> Result<ValidatedPacket<'_>, DropReason> {
    use DropReason::*;
    if wire_len as usize != frame.len() || wire_len as u64 != frame.len() as u64 {
        return Err(WireLengthMismatch);
    }
    if frame.len() < ETH_LEN {
        return Err(TooShortEthernet);
    }
    if frame[..6] != [0xff; 6] {
        return Err(NotBroadcastMac);
    }
    if frame[12..14] != [0x08, 0x00] {
        return Err(NotIpv4EtherType);
    }
    let ip = &frame[ETH_LEN..];
    if ip.len() < 20 {
        return Err(TooShortIp);
    }
    if ip[0] >> 4 != 4 {
        return Err(BadIpVersion);
    }
    let ihl = (ip[0] & 0x0f) as usize * 4;
    if ihl < 20 || ip.len() < ihl {
        return Err(BadIhl);
    }
    let total = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    if total < ihl + UDP_LEN || total > ip.len() {
        return Err(BadTotalLength);
    }
    if ip[9] != 17 {
        return Err(NotUdp);
    }
    // reserved bit, MF, or nonzero fragment offset; DF allowed
    if u16::from_be_bytes([ip[6], ip[7]]) & 0xbfff != 0 {
        return Err(FragmentedOrReservedFlag);
    }
    let udp_len = u16::from_be_bytes([ip[ihl + 4], ip[ihl + 5]]) as usize;
    if udp_len < UDP_LEN || udp_len != total - ihl {
        return Err(BadUdpLength);
    }
    Ok(ValidatedPacket { frame, ihl })
}

impl ValidatedPacket<'_> {
    pub fn source_ip(&self) -> [u8; 4] {
        self.frame[ETH_LEN + 12..ETH_LEN + 16].try_into().unwrap()
    }

    pub fn source_port(&self) -> u16 {
        let o = ETH_LEN + self.ihl;
        u16::from_be_bytes([self.frame[o], self.frame[o + 1]])
    }

    pub fn destination_port(&self) -> u16 {
        let o = ETH_LEN + self.ihl;
        u16::from_be_bytes([self.frame[o + 2], self.frame[o + 3]])
    }

    /// Exact copy, or (rewrite && dest != 255.255.255.255) dest->limited
    /// broadcast with recomputed IPv4 checksum and UDP checksum 0.
    pub fn forwarding_bytes(&self, rewrite: bool) -> Vec<u8> {
        let mut out = self.frame.to_vec();
        let d = ETH_LEN + 16;
        if !rewrite || out[d..d + 4] == [255; 4] {
            return out;
        }
        out[d..d + 4].copy_from_slice(&[255; 4]);
        let h = ETH_LEN;
        out[h + 10] = 0;
        out[h + 11] = 0;
        let mut sum: u32 = out[h..h + self.ihl]
            .chunks(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]) as u32)
            .sum();
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        out[h + 10..h + 12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        let u = ETH_LEN + self.ihl;
        out[u + 6] = 0;
        out[u + 7] = 0;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 20-byte IP header (no options), 4-byte UDP payload, dest 192.168.1.255.
    fn base() -> Vec<u8> {
        let mut f = vec![0xff; 6];
        f.extend([0x02, 0, 0, 0, 0, 1, 0x08, 0x00]);
        f.extend([0x45, 0, 0, 32, 0x12, 0x34, 0x40, 0, 64, 17, 0xaa, 0xbb]);
        f.extend([192, 168, 1, 10, 192, 168, 1, 255]);
        f.extend([0x30, 0x39, 0x1f, 0x90, 0, 12, 0xde, 0xad, 1, 2, 3, 4]);
        f
    }

    fn check(f: &[u8]) -> Result<ValidatedPacket<'_>, DropReason> {
        validate(f, f.len() as u32)
    }

    fn mutated(i: usize, v: u8) -> Vec<u8> {
        let mut f = base();
        f[i] = v;
        f
    }

    #[test]
    fn accepts_and_accessors() {
        let f = base();
        let p = check(&f).unwrap();
        assert_eq!(p.source_ip(), [192, 168, 1, 10]);
        assert_eq!(p.source_port(), 12345);
        assert_eq!(p.destination_port(), 8080);
    }

    #[test]
    fn every_prefix_rejected() {
        let f = base();
        for n in 0..f.len() {
            assert!(validate(&f[..n], n as u32).is_err(), "prefix {n}");
        }
    }

    #[test]
    fn wire_len_mismatch() {
        let f = base();
        let n = f.len() as u32;
        assert_eq!(
            validate(&f, n + 1).err(),
            Some(DropReason::WireLengthMismatch)
        );
        assert_eq!(
            validate(&f, n - 1).err(),
            Some(DropReason::WireLengthMismatch)
        );
    }

    #[test]
    fn malformed_fields() {
        use DropReason::*;
        assert_eq!(check(&mutated(0, 0xfe)).err(), Some(NotBroadcastMac));
        assert_eq!(check(&mutated(12, 0x81)).err(), Some(NotIpv4EtherType)); // VLAN tag
        assert_eq!(check(&mutated(13, 0x06)).err(), Some(NotIpv4EtherType));
        assert_eq!(check(&mutated(14, 0x65)).err(), Some(BadIpVersion));
        assert_eq!(check(&mutated(14, 0x44)).err(), Some(BadIhl));
        assert_eq!(check(&mutated(14, 0x4f)).err(), Some(BadIhl)); // options exceed frame
        assert_eq!(check(&mutated(23, 6)).err(), Some(NotUdp));
        assert_eq!(check(&mutated(17, 27)).err(), Some(BadTotalLength)); // < IHL+8
        assert_eq!(check(&mutated(17, 33)).err(), Some(BadTotalLength)); // > payload
        assert_eq!(check(&mutated(39, 11)).err(), Some(BadUdpLength));
        assert_eq!(check(&mutated(39, 7)).err(), Some(BadUdpLength));
    }

    #[test]
    fn fragments_and_flags() {
        use DropReason::*;
        assert!(check(&mutated(20, 0x40)).is_ok()); // DF
        assert_eq!(
            check(&mutated(20, 0x80)).err(),
            Some(FragmentedOrReservedFlag)
        );
        assert_eq!(
            check(&mutated(20, 0x20)).err(),
            Some(FragmentedOrReservedFlag)
        );
        assert_eq!(check(&mutated(21, 1)).err(), Some(FragmentedOrReservedFlag));
        assert_eq!(
            check(&mutated(20, 0x5f)).err(),
            Some(FragmentedOrReservedFlag)
        );
    }

    #[test]
    fn rewrite_golden_checksum() {
        let f = base();
        let out = check(&f).unwrap().forwarding_bytes(true);
        assert_eq!(&out[30..34], &[255; 4]);
        // independently computed (Python) over header with dest 255.255.255.255
        assert_eq!(&out[24..26], &[0x66, 0xe7]);
        assert_eq!(&out[40..42], &[0, 0]); // UDP checksum
        assert_eq!(&out[..24], &f[..24]); // MAC/TTL/ids preserved except csum below
        let mut exp = f.clone();
        exp[24..26].copy_from_slice(&[0x66, 0xe7]);
        exp[30..34].copy_from_slice(&[255; 4]);
        exp[40] = 0;
        exp[41] = 0;
        assert_eq!(out, exp);
    }

    #[test]
    fn identity_disabled_and_already_broadcast() {
        let f = base();
        assert_eq!(check(&f).unwrap().forwarding_bytes(false), f);
        let mut b = base();
        b[30..34].copy_from_slice(&[255; 4]);
        assert_eq!(check(&b).unwrap().forwarding_bytes(true), b);
    }

    #[test]
    fn options_padding_empty_payload() {
        // IHL=6 (NOP,NOP,NOP,EOL), 4-byte payload, 6 padding bytes
        let mut f = vec![0xff; 6];
        f.extend([2, 0, 0, 0, 0, 1, 8, 0]);
        f.extend([0x46, 0, 0, 36, 0x12, 0x34, 0x40, 0, 64, 17, 0, 0]);
        f.extend([192, 168, 1, 10, 192, 168, 1, 255, 1, 1, 1, 0]);
        f.extend([0x30, 0x39, 0x1f, 0x90, 0, 12, 0xde, 0xad, 1, 2, 3, 4]);
        f.extend([9, 9, 9, 9, 9, 9]);
        let p = check(&f).unwrap();
        assert_eq!(p.source_port(), 12345);
        assert_eq!(p.destination_port(), 8080);
        let out = p.forwarding_bytes(true);
        assert_eq!(&out[24..26], &[0x63, 0xe2]); // checksum covers options
        assert_eq!(&out[out.len() - 6..], &[9; 6]); // padding retained
        assert_eq!(&out[44..46], &[0, 0]);
        // truncated options
        assert!(check(&f[..14 + 22]).is_err());

        // empty UDP payload, total len 28
        let mut e = base();
        e.truncate(14 + 28);
        e[17] = 28;
        e[39] = 8;
        assert!(check(&e).is_ok());
    }

    #[test]
    fn udp_len_exceeding_ip_payload_rejected_despite_padding() {
        // UDP length 14 > IP payload 12, but Ethernet padding makes the frame cover it
        let mut f = base();
        f[39] = 14;
        f.extend([0; 6]);
        assert_eq!(check(&f).err(), Some(DropReason::BadUdpLength));
    }
}
