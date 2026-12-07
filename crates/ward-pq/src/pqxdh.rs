use hkdf::Hkdf;
use ml_kem::{Encapsulate, kem::Decapsulate};
use sha2::Sha512;
use zeroize::Zeroize;

use crate::error::{PqError, PqResult};
use crate::keys::{
    compute_fingerprint, generate_mlkem_pair, generate_x25519_pair, mlkem_dk_from_seed,
    parse_and_verify_bundle, parse_mlkem_ek, verify_ik_bind, x25519_dh,
};
use crate::types::{
    IdentityState, MLKEM1024_CT_LEN, PendingPqxdh, PubBytes, PublicBundle, RatchetCoreState,
    SecretBytes, SessionState,
};

pub struct PqxdhHeader {
    pub sender_ik_ed: [u8; 32],
    pub sender_ik_x: [u8; 32],
    pub sender_ik_bind_sig: [u8; 64],
    pub ek_a_pk: [u8; 32],
    pub spk_id: u32,
    pub opk_id: Option<u32>,
    pub pq_key_id: u32,
    pub is_pqopk: bool,
    pub pq_ct: Vec<u8>,
}

fn pqxdh_info(init_jid: &str, init_dev: u32, resp_jid: &str, resp_dev: u32) -> PqResult<Vec<u8>> {
    let init_b = init_jid.as_bytes();
    let resp_b = resp_jid.as_bytes();
    let init_len = u16::try_from(init_b.len())
        .map_err(|_| PqError::InvalidInput("initiator jid too long".into()))?;
    let resp_len = u16::try_from(resp_b.len())
        .map_err(|_| PqError::InvalidInput("responder jid too long".into()))?;
    let mut info = Vec::with_capacity(15 + 2 + init_b.len() + 4 + 2 + resp_b.len() + 4);
    info.extend_from_slice(b"ward:pq:0:pqxdh");
    info.extend_from_slice(&init_len.to_be_bytes());
    info.extend_from_slice(init_b);
    info.extend_from_slice(&init_dev.to_be_bytes());
    info.extend_from_slice(&resp_len.to_be_bytes());
    info.extend_from_slice(resp_b);
    info.extend_from_slice(&resp_dev.to_be_bytes());
    Ok(info)
}

fn derive_pqxdh_keys(
    dh1: &SecretBytes<32>,
    dh2: &SecretBytes<32>,
    dh3: &SecretBytes<32>,
    dh4: Option<&SecretBytes<32>>,
    ss_pq: &[u8; 32],
    init_jid: &str,
    init_dev: u32,
    resp_jid: &str,
    resp_dev: u32,
) -> PqResult<(SecretBytes<32>, SecretBytes<32>)> {
    let mut ikm = Vec::with_capacity(32 + 32 * 4 + 32);
    ikm.extend_from_slice(&[0xFFu8; 32]);
    ikm.extend_from_slice(&dh1.0);
    ikm.extend_from_slice(&dh2.0);
    ikm.extend_from_slice(&dh3.0);
    if let Some(d4) = dh4 {
        ikm.extend_from_slice(&d4.0);
    }
    ikm.extend_from_slice(ss_pq);

    let salt = [0u8; 64];
    let info = pqxdh_info(init_jid, init_dev, resp_jid, resp_dev)?;
    let hk = Hkdf::<Sha512>::new(Some(&salt), &ikm);
    let mut okm = [0u8; 64];
    let expand_res = hk.expand(&info, &mut okm);
    ikm.zeroize();
    if expand_res.is_err() {
        okm.zeroize();
        return Err(PqError::CryptoFailure("pqxdh hkdf expand failed".into()));
    }

    let mut rk = [0u8; 32];
    let mut ck = [0u8; 32];
    rk.copy_from_slice(&okm[..32]);
    ck.copy_from_slice(&okm[32..64]);
    okm.zeroize();
    Ok((SecretBytes(rk), SecretBytes(ck)))
}

pub fn init_session(
    identity: &IdentityState,
    own_jid: &str,
    peer_jid: &str,
    peer_device_id: u32,
    peer_bundle_json: &str,
) -> PqResult<(SessionState, String)> {
    if identity.own_jid != own_jid {
        return Err(PqError::InvalidInput(format!(
            "own_jid mismatch: state has {}, got {own_jid}",
            identity.own_jid
        )));
    }
    let bundle: PublicBundle = serde_json::from_str(peer_bundle_json)
        .map_err(|e| PqError::InvalidInput(format!("invalid peer_bundle_json: {e}")))?;
    let verified = parse_and_verify_bundle(own_jid, peer_jid, peer_device_id, &bundle)?;

    // Generate ephemeral X25519 EK_A
    let (mut ek_a_sk, ek_a_pk) = generate_x25519_pair()?;

    let pick_index = |len: usize| -> PqResult<usize> {
        let mut buf = [0u8; 8];
        getrandom::fill(&mut buf).map_err(|e| PqError::CryptoFailure(format!("getrandom failed: {e}")))?;
        Ok((u64::from_le_bytes(buf) as usize) % len)
    };

    // Choose a random PQOPK if available, else fallback to PQSPK
    let (pq_key_id, is_pqopk, pq_ek_bytes) = if !verified.pqopks.is_empty() {
        let idx = pick_index(verified.pqopks.len())?;
        let (id, ek) = &verified.pqopks[idx];
        (*id, true, ek.as_slice())
    } else {
        (verified.pqspk_id, false, verified.pqspk.as_slice())
    };
    let pq_ek = parse_mlkem_ek(pq_ek_bytes)?;
    let (pq_ct_arr, mut ss_pq_arr) = pq_ek.encapsulate();
    let pq_ct = pq_ct_arr.as_slice().to_vec();
    let mut ss_pq = [0u8; 32];
    ss_pq.copy_from_slice(ss_pq_arr.as_slice());
    ss_pq_arr.zeroize();

    // Choose a random classical OPK if available
    let (opk_id, opk_pk) = if !verified.opks.is_empty() {
        let idx = pick_index(verified.opks.len())?;
        let (id, pk) = &verified.opks[idx];
        (Some(*id), Some(*pk))
    } else {
        (None, None)
    };

    // Compute DH1..DH4
    let dh1 = x25519_dh(&identity.ik_x_sk.0, &verified.spk)?;
    let dh2 = x25519_dh(&ek_a_sk.0, &verified.ik_x)?;
    let dh3 = x25519_dh(&ek_a_sk.0, &verified.spk)?;
    let dh4 = match opk_pk {
        Some(ref pk) => Some(x25519_dh(&ek_a_sk.0, pk)?),
        None => None,
    };
    ek_a_sk.zeroize();

    let (rk_0, ck_init) = derive_pqxdh_keys(
        &dh1,
        &dh2,
        &dh3,
        dh4.as_ref(),
        &ss_pq,
        own_jid,
        identity.device_id,
        peer_jid,
        peer_device_id,
    )?;
    ss_pq.zeroize();

    // Initialize Double Ratchet + SPQR state
    let (dhs_sk, dhs_pk) = generate_x25519_pair()?;
    let (own_pq_seed, own_pq_ek) = generate_mlkem_pair()?;

    let core = RatchetCoreState {
        peer_jid: peer_jid.to_string(),
        peer_device_id,
        peer_ik_ed: verified.ik_ed,
        peer_ik_x: verified.ik_x,
        peer_fingerprint: verified.fingerprint.clone(),
        rk: rk_0,
        ck_s: Some(ck_init),
        ck_r: None,
        dhs_sk,
        dhs_pk,
        dhr: Some(verified.spk),
        ns: 0,
        nr: 0,
        pn: 0,
        needs_send_ratchet: false,
        pending_pqxdh: Some(PendingPqxdh {
            ek_a_pk,
            spk_id: verified.spk_id,
            opk_id,
            pq_key_id,
            is_pqopk,
            pq_ct: PubBytes(pq_ct),
        }),
        initial_pqxdh_ek: None,
        own_pq_epoch_id: 1,
        own_pq_seed,
        own_pq_ek: PubBytes(own_pq_ek),
        past_pq_keys: Vec::new(),
        peer_pq_epoch_id: None,
        peer_pq_ek: None,
        last_encapsulated_pq_epoch: None,
        msgs_since_last_spqr: 0,
        active_spqr_ct: None,
        skipped_keys: Vec::new(),
        has_received: false,
    };

    Ok((
        SessionState {
            version: 1,
            primary: core,
            secondary: Vec::new(),
        },
        verified.fingerprint,
    ))
}

pub struct ResponderInitResult {
    pub core: RatchetCoreState,
    pub consumed_opk_id: Option<u32>,
    pub consumed_pqopk_id: Option<u32>,
}

pub fn respond_pqxdh(
    identity: &IdentityState,
    own_jid: &str,
    sender_jid: &str,
    sender_device_id: u32,
    header: &PqxdhHeader,
    sender_dh_pub: [u8; 32],
) -> PqResult<ResponderInitResult> {
    if identity.own_jid != own_jid {
        return Err(PqError::InvalidInput("own_jid mismatch".into()));
    }
    verify_ik_bind(
        &header.sender_ik_ed,
        sender_device_id,
        sender_jid,
        &header.sender_ik_x,
        &header.sender_ik_bind_sig,
    )?;

    if header.pq_ct.len() != MLKEM1024_CT_LEN {
        return Err(PqError::InvalidInput(format!(
            "invalid pqxdh ct length: {}",
            header.pq_ct.len()
        )));
    }

    // Locate SPK (current or recent previous)
    let spk = if identity.spk.id == header.spk_id {
        &identity.spk
    } else if let Some(prev) = identity.prev_spks.iter().find(|s| s.id == header.spk_id) {
        prev
    } else {
        return Err(PqError::InvalidKey(format!(
            "unknown spk_id {}",
            header.spk_id
        )));
    };

    // Locate PQ key (PQOPK or PQSPK)
    let (pq_seed, consumed_pqopk_id) = if header.is_pqopk {
        let rec = identity
            .pqopks
            .iter()
            .find(|p| p.id == header.pq_key_id)
            .ok_or_else(|| PqError::InvalidKey(format!("unknown or consumed pqopk_id {}", header.pq_key_id)))?;
        (&rec.seed, Some(rec.id))
    } else if identity.pqspk.id == header.pq_key_id {
        (&identity.pqspk.seed, None)
    } else if let Some(prev) = identity.prev_pqspks.iter().find(|p| p.id == header.pq_key_id) {
        (&prev.seed, None)
    } else {
        return Err(PqError::InvalidKey(format!(
            "unknown pqspk_id {}",
            header.pq_key_id
        )));
    };

    // Locate OPK if specified
    let (opk_sk, consumed_opk_id) = match header.opk_id {
        Some(id) => {
            let rec = identity
                .opks
                .iter()
                .find(|o| o.id == id)
                .ok_or_else(|| PqError::InvalidKey(format!("unknown or consumed opk_id {id}")))?;
            (Some(&rec.sk), Some(rec.id))
        }
        None => (None, None),
    };

    // Decapsulate ML-KEM-1024
    let dk = mlkem_dk_from_seed(pq_seed);
    let mut ss_pq_arr = dk
        .decapsulate_slice(&header.pq_ct)
        .map_err(|_| PqError::CryptoFailure("ml-kem decapsulate slice failed".into()))?;
    let mut ss_pq = [0u8; 32];
    ss_pq.copy_from_slice(ss_pq_arr.as_slice());
    ss_pq_arr.zeroize();

    // Compute DH1..DH4 matching initiator
    let dh1 = x25519_dh(&spk.sk.0, &header.sender_ik_x)?;
    let dh2 = x25519_dh(&identity.ik_x_sk.0, &header.ek_a_pk)?;
    let dh3 = x25519_dh(&spk.sk.0, &header.ek_a_pk)?;
    let dh4 = match opk_sk {
        Some(sk) => Some(x25519_dh(&sk.0, &header.ek_a_pk)?),
        None => None,
    };

    let (rk_0, ck_init) = derive_pqxdh_keys(
        &dh1,
        &dh2,
        &dh3,
        dh4.as_ref(),
        &ss_pq,
        sender_jid,
        sender_device_id,
        own_jid,
        identity.device_id,
    )?;
    ss_pq.zeroize();

    let (own_pq_seed, own_pq_ek) = generate_mlkem_pair()?;
    let sender_fingerprint = compute_fingerprint(&header.sender_ik_ed, &header.sender_ik_x);

    let core = RatchetCoreState {
        peer_jid: sender_jid.to_string(),
        peer_device_id: sender_device_id,
        peer_ik_ed: header.sender_ik_ed,
        peer_ik_x: header.sender_ik_x,
        peer_fingerprint: sender_fingerprint,
        rk: rk_0,
        ck_s: None,
        ck_r: Some(ck_init),
        dhs_sk: spk.sk.clone(),
        dhs_pk: spk.pk,
        dhr: Some(sender_dh_pub),
        ns: 0,
        nr: 0,
        pn: 0,
        needs_send_ratchet: true,
        pending_pqxdh: None,
        initial_pqxdh_ek: Some(header.ek_a_pk),
        own_pq_epoch_id: 1,
        own_pq_seed,
        own_pq_ek: PubBytes(own_pq_ek),
        past_pq_keys: Vec::new(),
        peer_pq_epoch_id: None,
        peer_pq_ek: None,
        last_encapsulated_pq_epoch: None,
        msgs_since_last_spqr: 0,
        active_spqr_ct: None,
        skipped_keys: Vec::new(),
        has_received: false,
    };

    Ok(ResponderInitResult {
        core,
        consumed_opk_id,
        consumed_pqopk_id,
    })
}
