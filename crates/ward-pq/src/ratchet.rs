use std::collections::BTreeMap;

use aes_gcm::{
    Aes256Gcm, Key, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use ml_kem::{Encapsulate, kem::Decapsulate};
use sha2::{Digest, Sha256, Sha512};
use zeroize::Zeroize;

use crate::error::{PqError, PqResult};
use crate::keys::{
    generate_mlkem_pair, generate_x25519_pair, mlkem_dk_from_seed, parse_mlkem_ek, random_bytes,
    validate_jid, x25519_dh,
};
use crate::pqxdh::{PqxdhHeader, respond_pqxdh};
use crate::types::{
    CachedSpqrCt, DecryptOutput, EncryptOutput, EncryptedEnvelopeOut, IdentityState,
    MAX_PAST_PQ_KEYS, MAX_SECONDARY_SESSIONS, MAX_SKIP, MAX_SKIPPED_CACHE, MLKEM1024_CT_LEN,
    MLKEM1024_EK_LEN, PqEpochSecret, PubBytes, RatchetCoreState, SPQR_INTERVAL, SecretBytes,
    SessionState, SkippedKeyEntry, TargetInput, b64_decode, b64_encode,
};

const ENV_VERSION: u8 = 0x01;
const FLAG_PQXDH: u8 = 0x01;
const FLAG_HAS_OPK: u8 = 0x02;
const FLAG_IS_PQOPK: u8 = 0x04;
const FLAG_HAS_SPQR_CT: u8 = 0x08;
const FLAG_HAS_NEXT_PQ_EK: u8 = 0x10;
const VALID_FLAGS_MASK: u8 =
    FLAG_PQXDH | FLAG_HAS_OPK | FLAG_IS_PQOPK | FLAG_HAS_SPQR_CT | FLAG_HAS_NEXT_PQ_EK;

struct ParsedEnvelope {
    pqxdh: Option<PqxdhHeader>,
    dh_pub: [u8; 32],
    pn: u32,
    n: u32,
    spqr: Option<(u32, Vec<u8>)>,
    next_pq: Option<(u32, Vec<u8>)>,
    ciphertext: Vec<u8>,
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    let out = h.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

fn kdf_chain_step(ck: &SecretBytes<32>) -> PqResult<(SecretBytes<32>, SecretBytes<12>, SecretBytes<32>)> {
    let mut mac1 = <Hmac<Sha512> as hmac::KeyInit>::new_from_slice(&ck.0)
        .map_err(|_| PqError::CryptoFailure("hmac init failed".into()))?;
    mac1.update(&[0x01]);
    let mut seed = mac1.finalize().into_bytes();

    let mut mac2 = <Hmac<Sha512> as hmac::KeyInit>::new_from_slice(&ck.0)
        .map_err(|_| PqError::CryptoFailure("hmac init failed".into()))?;
    mac2.update(&[0x02]);
    let mut ck_full = mac2.finalize().into_bytes();
    let mut ck_next = [0u8; 32];
    ck_next.copy_from_slice(&ck_full[..32]);
    ck_full.zeroize();

    let hk = Hkdf::<Sha512>::from_prk(seed.as_slice())
        .map_err(|_| PqError::CryptoFailure("hkdf from_prk failed".into()))?;
    let mut okm = [0u8; 44];
    let res = hk.expand(b"ward:pq:0:msg-aead", &mut okm);
    seed.zeroize();
    if res.is_err() {
        okm.zeroize();
        ck_next.zeroize();
        return Err(PqError::CryptoFailure("msg-aead hkdf expand failed".into()));
    }

    let mut mk = [0u8; 32];
    let mut nonce = [0u8; 12];
    mk.copy_from_slice(&okm[..32]);
    nonce.copy_from_slice(&okm[32..44]);
    okm.zeroize();

    Ok((SecretBytes(mk), SecretBytes(nonce), SecretBytes(ck_next)))
}

fn kdf_rk_dh(rk: &SecretBytes<32>, dh_out: &SecretBytes<32>) -> PqResult<(SecretBytes<32>, SecretBytes<32>)> {
    let hk = Hkdf::<Sha512>::new(Some(&rk.0), &dh_out.0);
    let mut okm = [0u8; 64];
    if hk.expand(b"ward:pq:0:dr-dh", &mut okm).is_err() {
        okm.zeroize();
        return Err(PqError::CryptoFailure("dr-dh hkdf expand failed".into()));
    }
    let mut rk_next = [0u8; 32];
    let mut ck_next = [0u8; 32];
    rk_next.copy_from_slice(&okm[..32]);
    ck_next.copy_from_slice(&okm[32..64]);
    okm.zeroize();
    Ok((SecretBytes(rk_next), SecretBytes(ck_next)))
}

fn kdf_rk_dh_spqr(
    rk: &SecretBytes<32>,
    dh_out: &SecretBytes<32>,
    ss_pq: &[u8; 32],
    pq_epoch_id: u32,
) -> PqResult<(SecretBytes<32>, SecretBytes<32>)> {
    // First mix ss_pq via SPQR domain tag or atomic dh_out || ss_pq
    let mut ikm = [0u8; 64];
    ikm[..32].copy_from_slice(&dh_out.0);
    ikm[32..64].copy_from_slice(ss_pq);
    let mut info = Vec::with_capacity(16 + 4);
    info.extend_from_slice(b"ward:pq:0:dr-pq");
    info.extend_from_slice(&pq_epoch_id.to_be_bytes());
    let hk = Hkdf::<Sha512>::new(Some(&rk.0), &ikm);
    ikm.zeroize();
    let mut okm = [0u8; 64];
    if hk.expand(&info, &mut okm).is_err() {
        okm.zeroize();
        return Err(PqError::CryptoFailure("dr-pq hkdf expand failed".into()));
    }
    let mut rk_next = [0u8; 32];
    let mut ck_next = [0u8; 32];
    rk_next.copy_from_slice(&okm[..32]);
    ck_next.copy_from_slice(&okm[32..64]);
    okm.zeroize();
    Ok((SecretBytes(rk_next), SecretBytes(ck_next)))
}

fn outer_ad(sender_jid: &str, sender_device_id: u32) -> PqResult<Vec<u8>> {
    validate_jid(sender_jid)?;
    let jb = sender_jid.as_bytes();
    let jlen = u16::try_from(jb.len())
        .map_err(|_| PqError::InvalidInput("sender_jid too long".into()))?;
    let mut ad = Vec::with_capacity(13 + 2 + jb.len() + 4);
    ad.extend_from_slice(b"ward:pq:0:sce");
    ad.extend_from_slice(&jlen.to_be_bytes());
    ad.extend_from_slice(jb);
    ad.extend_from_slice(&sender_device_id.to_be_bytes());
    Ok(ad)
}

#[allow(clippy::too_many_arguments)]
fn envelope_ad(
    ik_ed_sender: &[u8; 32],
    ik_x_sender: &[u8; 32],
    ik_ed_recv: &[u8; 32],
    ik_x_recv: &[u8; 32],
    sender_dev: u32,
    recv_dev: u32,
    dh_pub: &[u8; 32],
    pn: u32,
    n: u32,
    spqr: Option<(u32, &[u8])>,
    next_pq: Option<(u32, &[u8])>,
    pqxdh: Option<&PqxdhHeader>,
) -> Vec<u8> {
    let mut ad = Vec::with_capacity(256 + next_pq.map_or(0, |(_, e)| e.len()));
    ad.extend_from_slice(b"ward:pq:0:msg");
    ad.extend_from_slice(ik_ed_sender);
    ad.extend_from_slice(ik_x_sender);
    ad.extend_from_slice(ik_ed_recv);
    ad.extend_from_slice(ik_x_recv);
    ad.extend_from_slice(&sender_dev.to_be_bytes());
    ad.extend_from_slice(&recv_dev.to_be_bytes());
    ad.extend_from_slice(dh_pub);
    ad.extend_from_slice(&pn.to_be_bytes());
    ad.extend_from_slice(&n.to_be_bytes());
    match spqr {
        Some((tid, ct)) => {
            ad.push(1);
            ad.extend_from_slice(&tid.to_be_bytes());
            ad.extend_from_slice(&sha256_bytes(ct));
        }
        None => {
            ad.push(0);
            ad.extend_from_slice(&0u32.to_be_bytes());
            ad.extend_from_slice(&sha256_bytes(&[]));
        }
    }
    match next_pq {
        Some((eid, ek)) => {
            ad.push(1);
            ad.extend_from_slice(&eid.to_be_bytes());
            ad.extend_from_slice(ek);
        }
        None => {
            ad.push(0);
            ad.extend_from_slice(&0u32.to_be_bytes());
        }
    }
    match pqxdh {
        Some(h) => {
            ad.push(1);
            ad.extend_from_slice(&h.ek_a_pk);
            ad.extend_from_slice(&h.spk_id.to_be_bytes());
            match h.opk_id {
                Some(id) => {
                    ad.push(1);
                    ad.extend_from_slice(&id.to_be_bytes());
                }
                None => {
                    ad.push(0);
                    ad.extend_from_slice(&0u32.to_be_bytes());
                }
            }
            ad.push(u8::from(h.is_pqopk));
            ad.extend_from_slice(&h.pq_key_id.to_be_bytes());
            ad.extend_from_slice(&sha256_bytes(&h.pq_ct));
        }
        None => {
            ad.push(0);
        }
    }
    ad
}

fn aead_encrypt(key: &[u8; 32], nonce: &[u8; 12], plaintext: &[u8], ad: &[u8]) -> PqResult<Vec<u8>> {
    let cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(*key));
    let nonce_arr: Nonce<_> = (*nonce).into();
    cipher
        .encrypt(
            &nonce_arr,
            Payload {
                msg: plaintext,
                aad: ad,
            },
        )
        .map_err(|_| PqError::CryptoFailure("aes-256-gcm encryption failed".into()))
}

fn aead_decrypt(key: &[u8; 32], nonce: &[u8; 12], ciphertext: &[u8], ad: &[u8]) -> PqResult<Vec<u8>> {
    let cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(*key));
    let nonce_arr: Nonce<_> = (*nonce).into();
    cipher
        .decrypt(
            &nonce_arr,
            Payload {
                msg: ciphertext,
                aad: ad,
            },
        )
        .map_err(|_| PqError::CryptoFailure("aes-256-gcm authentication failed".into()))
}

#[allow(clippy::too_many_arguments)]
fn encode_envelope(
    pqxdh: Option<&PqxdhHeader>,
    dh_pub: &[u8; 32],
    pn: u32,
    n: u32,
    spqr: Option<(u32, &[u8])>,
    next_pq: Option<(u32, &[u8])>,
    aead_ct: &[u8],
) -> Vec<u8> {
    let mut flags = 0u8;
    if let Some(p) = pqxdh {
        flags |= FLAG_PQXDH;
        if p.opk_id.is_some() {
            flags |= FLAG_HAS_OPK;
        }
        if p.is_pqopk {
            flags |= FLAG_IS_PQOPK;
        }
    }
    if spqr.is_some() {
        flags |= FLAG_HAS_SPQR_CT;
    }
    if next_pq.is_some() {
        flags |= FLAG_HAS_NEXT_PQ_EK;
    }

    let mut out = Vec::with_capacity(128 + aead_ct.len() + 3200);
    out.push(ENV_VERSION);
    out.push(flags);

    if let Some(p) = pqxdh {
        out.extend_from_slice(&p.sender_ik_ed);
        out.extend_from_slice(&p.sender_ik_x);
        out.extend_from_slice(&p.sender_ik_bind_sig);
        out.extend_from_slice(&p.ek_a_pk);
        out.extend_from_slice(&p.spk_id.to_be_bytes());
        if let Some(opk_id) = p.opk_id {
            out.extend_from_slice(&opk_id.to_be_bytes());
        }
        out.extend_from_slice(&p.pq_key_id.to_be_bytes());
        out.extend_from_slice(&p.pq_ct);
    }

    out.extend_from_slice(dh_pub);
    out.extend_from_slice(&pn.to_be_bytes());
    out.extend_from_slice(&n.to_be_bytes());

    if let Some((tid, ct)) = spqr {
        out.extend_from_slice(&tid.to_be_bytes());
        out.extend_from_slice(ct);
    }

    if let Some((eid, ek)) = next_pq {
        out.extend_from_slice(&eid.to_be_bytes());
        out.extend_from_slice(ek);
    }

    out.extend_from_slice(aead_ct);
    out
}

fn read_exact<'a>(buf: &mut &'a [u8], len: usize, label: &str) -> PqResult<&'a [u8]> {
    if buf.len() < len {
        return Err(PqError::InvalidInput(format!(
            "truncated envelope reading {label}: need {len}, have {}",
            buf.len()
        )));
    }
    let (head, rest) = buf.split_at(len);
    *buf = rest;
    Ok(head)
}

fn read_arr<const N: usize>(buf: &mut &[u8], label: &str) -> PqResult<[u8; N]> {
    let slice = read_exact(buf, N, label)?;
    let mut arr = [0u8; N];
    arr.copy_from_slice(slice);
    Ok(arr)
}

fn read_u32(buf: &mut &[u8], label: &str) -> PqResult<u32> {
    let arr = read_arr::<4>(buf, label)?;
    Ok(u32::from_be_bytes(arr))
}

fn decode_envelope(raw: &[u8], expected_kex: &str) -> PqResult<ParsedEnvelope> {
    let mut cur = raw;
    let ver = read_arr::<1>(&mut cur, "version")?[0];
    if ver != ENV_VERSION {
        return Err(PqError::InvalidInput(format!("unsupported envelope version {ver}")));
    }
    let flags = read_arr::<1>(&mut cur, "flags")?[0];
    if flags & !VALID_FLAGS_MASK != 0 {
        return Err(PqError::InvalidInput("unknown envelope flags set".into()));
    }
    let is_pqxdh = (flags & FLAG_PQXDH) != 0;
    match expected_kex {
        "pqxdh" if is_pqxdh => {}
        "dr" if !is_pqxdh => {}
        _ => {
            return Err(PqError::InvalidInput(format!(
                "kex mismatch: stanza has {expected_kex}, envelope flags is_pqxdh={is_pqxdh}"
            )));
        }
    }

    let pqxdh = if is_pqxdh {
        let sender_ik_ed = read_arr::<32>(&mut cur, "sender_ik_ed")?;
        let sender_ik_x = read_arr::<32>(&mut cur, "sender_ik_x")?;
        let sender_ik_bind_sig = read_arr::<64>(&mut cur, "sender_ik_bind_sig")?;
        let ek_a_pk = read_arr::<32>(&mut cur, "ek_a_pk")?;
        let spk_id = read_u32(&mut cur, "spk_id")?;
        let opk_id = if (flags & FLAG_HAS_OPK) != 0 {
            Some(read_u32(&mut cur, "opk_id")?)
        } else {
            None
        };
        let is_pqopk = (flags & FLAG_IS_PQOPK) != 0;
        let pq_key_id = read_u32(&mut cur, "pq_key_id")?;
        let pq_ct = read_exact(&mut cur, MLKEM1024_CT_LEN, "pqxdh_ct")?.to_vec();
        Some(PqxdhHeader {
            sender_ik_ed,
            sender_ik_x,
            sender_ik_bind_sig,
            ek_a_pk,
            spk_id,
            opk_id,
            pq_key_id,
            is_pqopk,
            pq_ct,
        })
    } else {
        if (flags & (FLAG_HAS_OPK | FLAG_IS_PQOPK)) != 0 {
            return Err(PqError::InvalidInput("invalid pqxdh flags on dr envelope".into()));
        }
        None
    };

    let dh_pub = read_arr::<32>(&mut cur, "dh_pub")?;
    let pn = read_u32(&mut cur, "pn")?;
    let n = read_u32(&mut cur, "n")?;

    let spqr = if (flags & FLAG_HAS_SPQR_CT) != 0 {
        let tid = read_u32(&mut cur, "pq_target_id")?;
        let ct = read_exact(&mut cur, MLKEM1024_CT_LEN, "spqr_ct")?.to_vec();
        Some((tid, ct))
    } else {
        None
    };

    let next_pq = if (flags & FLAG_HAS_NEXT_PQ_EK) != 0 {
        let eid = read_u32(&mut cur, "next_pq_epoch_id")?;
        let ek = read_exact(&mut cur, MLKEM1024_EK_LEN, "next_pq_ek")?.to_vec();
        Some((eid, ek))
    } else {
        None
    };

    if cur.len() != 48 && cur.len() != 60 {
        return Err(PqError::InvalidInput(format!(
            "unexpected inner ciphertext length: {}",
            cur.len()
        )));
    }

    Ok(ParsedEnvelope {
        pqxdh,
        dh_pub,
        pn,
        n,
        spqr,
        next_pq,
        ciphertext: cur.to_vec(),
    })
}

fn push_skipped_key(core: &mut RatchetCoreState, entry: SkippedKeyEntry) {
    core.skipped_keys.push(entry);
    if core.skipped_keys.len() > MAX_SKIPPED_CACHE {
        let excess = core.skipped_keys.len() - MAX_SKIPPED_CACHE;
        core.skipped_keys.drain(0..excess);
    }
}

fn skip_message_keys(
    core: &mut RatchetCoreState,
    until: u32,
) -> PqResult<()> {
    if until < core.nr {
        return Err(PqError::Protocol("cannot skip backwards".into()));
    }
    let count = until - core.nr;
    if count > MAX_SKIP {
        return Err(PqError::Protocol(format!(
            "skipped message count {count} exceeds MAX_SKIP ({MAX_SKIP})"
        )));
    }
    if count == 0 {
        return Ok(());
    }
    let dh_pub = core
        .dhr
        .ok_or_else(|| PqError::Protocol("missing dhr while skipping keys".into()))?;
    while core.nr < until {
        let ck = core
            .ck_r
            .as_ref()
            .ok_or_else(|| PqError::Protocol("missing receiving chain key while skipping".into()))?;
        let (mk, nonce, ck_next) = kdf_chain_step(ck)?;
        let n = core.nr;
        core.ck_r = Some(ck_next);
        core.nr += 1;
        push_skipped_key(core, SkippedKeyEntry { dh_pub, n, mk, nonce });
    }
    Ok(())
}

fn take_skipped_key(core: &mut RatchetCoreState, dh_pub: &[u8; 32], n: u32) -> Option<SkippedKeyEntry> {
    if let Some(pos) = core
        .skipped_keys
        .iter()
        .position(|e| &e.dh_pub == dh_pub && e.n == n)
    {
        Some(core.skipped_keys.remove(pos))
    } else {
        None
    }
}

fn maybe_rotate_own_pq_on_send(core: &mut RatchetCoreState) -> PqResult<()> {
    // Proactively rotate own PQ key every SPQR_INTERVAL sent messages if past cache has room
    if core.msgs_since_last_spqr > 0
        && core.msgs_since_last_spqr % SPQR_INTERVAL == 0
        && core.past_pq_keys.len() < MAX_PAST_PQ_KEYS
    {
        let old_epoch = core.own_pq_epoch_id;
        let old_seed = core.own_pq_seed.clone();
        let (new_seed, new_ek) = generate_mlkem_pair()?;
        core.own_pq_epoch_id = core
            .own_pq_epoch_id
            .checked_add(1)
            .ok_or_else(|| PqError::Protocol("pq epoch overflow".into()))?;
        core.own_pq_seed = new_seed;
        core.own_pq_ek = PubBytes(new_ek);
        core.past_pq_keys.push(PqEpochSecret {
            epoch_id: old_epoch,
            seed: old_seed,
        });
    }
    Ok(())
}

fn encrypt_core(
    identity: &IdentityState,
    core: &mut RatchetCoreState,
    inner_plaintext: &[u8],
) -> PqResult<(String, String)> {
    let has_fresh_peer_pq = matches!(
        (core.peer_pq_epoch_id, &core.peer_pq_ek),
        (Some(eid), Some(_)) if core.last_encapsulated_pq_epoch != Some(eid)
    );

    let trigger_ratchet = core.needs_send_ratchet
        || core.ck_s.is_none()
        || (core.msgs_since_last_spqr >= SPQR_INTERVAL && has_fresh_peer_pq && core.dhr.is_some());

    if trigger_ratchet {
        let dhr = core
            .dhr
            .ok_or_else(|| PqError::Protocol("cannot perform DH ratchet without peer dhr".into()))?;
        let (new_dhs_sk, new_dhs_pk) = generate_x25519_pair()?;
        let dh_out = x25519_dh(&new_dhs_sk.0, &dhr)?;

        let (rk_next, ck_s_next, new_active_spqr) = if has_fresh_peer_pq {
            let eid = core.peer_pq_epoch_id.expect("checked above");
            let ek_bytes = &core.peer_pq_ek.as_ref().expect("checked above").0;
            let ek = parse_mlkem_ek(ek_bytes)?;
            let (ct_arr, mut ss_arr) = ek.encapsulate();
            let mut ss = [0u8; 32];
            ss.copy_from_slice(ss_arr.as_slice());
            ss_arr.zeroize();
            let res = kdf_rk_dh_spqr(&core.rk, &dh_out, &ss, eid);
            ss.zeroize();
            let (rk_n, ck_n) = res?;
            core.last_encapsulated_pq_epoch = Some(eid);
            core.msgs_since_last_spqr = 0;
            (
                rk_n,
                ck_n,
                Some(CachedSpqrCt {
                    pq_target_id: eid,
                    pq_ct: PubBytes(ct_arr.as_slice().to_vec()),
                }),
            )
        } else {
            let (rk_n, ck_n) = kdf_rk_dh(&core.rk, &dh_out)?;
            (rk_n, ck_n, None)
        };

        core.pn = core.ns;
        core.ns = 0;
        core.dhs_sk = new_dhs_sk;
        core.dhs_pk = new_dhs_pk;
        core.rk = rk_next;
        core.ck_s = Some(ck_s_next);
        core.needs_send_ratchet = false;
        core.active_spqr_ct = new_active_spqr;
    }

    maybe_rotate_own_pq_on_send(core)?;

    let ck_s = core
        .ck_s
        .as_ref()
        .ok_or_else(|| PqError::Protocol("missing sending chain key".into()))?;
    let (mk, nonce, ck_next) = kdf_chain_step(ck_s)?;
    let n = core.ns;
    core.ns = core
        .ns
        .checked_add(1)
        .ok_or_else(|| PqError::Protocol("message counter overflow".into()))?;
    core.ck_s = Some(ck_next);
    core.msgs_since_last_spqr = core.msgs_since_last_spqr.saturating_add(1);

    let pqxdh_hdr = core.pending_pqxdh.as_ref().map(|p| PqxdhHeader {
        sender_ik_ed: identity.ik_ed_pk,
        sender_ik_x: identity.ik_x_pk,
        sender_ik_bind_sig: identity.ik_bind_sig,
        ek_a_pk: p.ek_a_pk,
        spk_id: p.spk_id,
        opk_id: p.opk_id,
        pq_key_id: p.pq_key_id,
        is_pqopk: p.is_pqopk,
        pq_ct: p.pq_ct.0.clone(),
    });

    let spqr_pair = core
        .active_spqr_ct
        .as_ref()
        .map(|s| (s.pq_target_id, s.pq_ct.0.as_slice()));
    let next_pq_pair = Some((core.own_pq_epoch_id, core.own_pq_ek.0.as_slice()));

    let ad = envelope_ad(
        &identity.ik_ed_pk,
        &identity.ik_x_pk,
        &core.peer_ik_ed,
        &core.peer_ik_x,
        identity.device_id,
        core.peer_device_id,
        &core.dhs_pk,
        core.pn,
        n,
        spqr_pair,
        next_pq_pair,
        pqxdh_hdr.as_ref(),
    );

    let ct = aead_encrypt(&mk.0, &nonce.0, inner_plaintext, &ad)?;
    let raw_env = encode_envelope(
        pqxdh_hdr.as_ref(),
        &core.dhs_pk,
        core.pn,
        n,
        spqr_pair,
        next_pq_pair,
        &ct,
    );
    let kex = if pqxdh_hdr.is_some() { "pqxdh" } else { "dr" };
    Ok((kex.to_string(), b64_encode(&raw_env)))
}

fn find_and_decapsulate_pq(
    core: &RatchetCoreState,
    pq_target_id: u32,
    spqr_ct: &[u8],
) -> PqResult<(SecretBytes<32>, bool)> {
    let mut ss = [0u8; 32];
    if core.own_pq_epoch_id == pq_target_id {
        let dk = mlkem_dk_from_seed(&core.own_pq_seed);
        let mut ss_arr = dk
            .decapsulate_slice(spqr_ct)
            .map_err(|_| PqError::CryptoFailure("spqr decapsulate failed".into()))?;
        ss.copy_from_slice(ss_arr.as_slice());
        ss_arr.zeroize();
        return Ok((SecretBytes(ss), true));
    }
    if let Some(past) = core.past_pq_keys.iter().find(|k| k.epoch_id == pq_target_id) {
        let dk = mlkem_dk_from_seed(&past.seed);
        let mut ss_arr = dk
            .decapsulate_slice(spqr_ct)
            .map_err(|_| PqError::CryptoFailure("spqr past decapsulate failed".into()))?;
        ss.copy_from_slice(ss_arr.as_slice());
        ss_arr.zeroize();
        return Ok((SecretBytes(ss), false));
    }
    Err(PqError::InvalidKey(format!(
        "unknown or already consumed pq_target_id {pq_target_id}"
    )))
}

fn consume_pq_epoch(core: &mut RatchetCoreState, pq_target_id: u32, was_current: bool) -> PqResult<()> {
    if was_current {
        let (new_seed, new_ek) = generate_mlkem_pair()?;
        core.own_pq_epoch_id = core
            .own_pq_epoch_id
            .checked_add(1)
            .ok_or_else(|| PqError::Protocol("pq epoch overflow".into()))?;
        core.own_pq_seed = new_seed;
        core.own_pq_ek = PubBytes(new_ek);
    } else if let Some(pos) = core.past_pq_keys.iter().position(|k| k.epoch_id == pq_target_id) {
        core.past_pq_keys.remove(pos);
    }
    Ok(())
}

/// Attempt to decrypt `env` against a mutable copy of `core`.
/// Only mutates `core` if AES-256-GCM authentication succeeds!
fn try_decrypt_with_core(
    identity: &IdentityState,
    core: &mut RatchetCoreState,
    env: &ParsedEnvelope,
    sender_jid: &str,
    sender_device_id: u32,
) -> PqResult<(Vec<u8>, bool)> {
    // Validate identity keys if this envelope carries a PQXDH header
    if let Some(ref hdr) = env.pqxdh {
        if hdr.sender_ik_ed != core.peer_ik_ed || hdr.sender_ik_x != core.peer_ik_x {
            return Err(PqError::InvalidSignature(
                "pqxdh identity keys do not match session identity keys".into(),
            ));
        }
    }

    // Validate next_pq_ek upfront if present
    if let Some((_, ref ek)) = env.next_pq {
        let _ = parse_mlkem_ek(ek)?;
    }

    let ad = envelope_ad(
        &core.peer_ik_ed,
        &core.peer_ik_x,
        &identity.ik_ed_pk,
        &identity.ik_x_pk,
        sender_device_id,
        identity.device_id,
        &env.dh_pub,
        env.pn,
        env.n,
        env.spqr.as_ref().map(|(id, ct)| (*id, ct.as_slice())),
        env.next_pq.as_ref().map(|(id, ek)| (*id, ek.as_slice())),
        env.pqxdh.as_ref(),
    );

    // Clone candidate state so failed authentication NEVER corrupts session state!
    let mut candidate = core.clone();
    let mut spqr_used = false;
    let mut consumed_pq_target: Option<(u32, bool)> = None;

    let inner_pt = if let Some(skipped) = take_skipped_key(&mut candidate, &env.dh_pub, env.n) {
        aead_decrypt(&skipped.mk.0, &skipped.nonce.0, &env.ciphertext, &ad)?
    } else {
        if candidate.dhr != Some(env.dh_pub) {
            if candidate.ck_r.is_some() {
                skip_message_keys(&mut candidate, env.pn)?;
            }
            let dh_out = x25519_dh(&candidate.dhs_sk.0, &env.dh_pub)?;
            let (rk_next, ck_r_next) = if let Some((tid, ref ct)) = env.spqr {
                let (ss_pq, was_current) = find_and_decapsulate_pq(&candidate, tid, ct)?;
                spqr_used = true;
                consumed_pq_target = Some((tid, was_current));
                kdf_rk_dh_spqr(&candidate.rk, &dh_out, &ss_pq.0, tid)?
            } else {
                kdf_rk_dh(&candidate.rk, &dh_out)?
            };
            candidate.rk = rk_next;
            candidate.ck_r = Some(ck_r_next);
            candidate.dhr = Some(env.dh_pub);
            candidate.nr = 0;
            candidate.needs_send_ratchet = true;
        }

        if env.n < candidate.nr {
            return Err(PqError::Protocol(format!(
                "duplicate or stale message number {} < {}",
                env.n, candidate.nr
            )));
        }
        skip_message_keys(&mut candidate, env.n)?;

        let ck_r = candidate
            .ck_r
            .as_ref()
            .ok_or_else(|| PqError::Protocol("missing receiving chain key".into()))?;
        let (mk, nonce, ck_next) = kdf_chain_step(ck_r)?;
        candidate.ck_r = Some(ck_next);
        candidate.nr = candidate
            .nr
            .checked_add(1)
            .ok_or_else(|| PqError::Protocol("receive counter overflow".into()))?;

        aead_decrypt(&mk.0, &nonce.0, &env.ciphertext, &ad)?
    };

    // Authentication succeeded! Commit post-auth updates on candidate.
    if let Some((tid, was_current)) = consumed_pq_target {
        consume_pq_epoch(&mut candidate, tid, was_current)?;
    }
    if let Some((eid, ek)) = &env.next_pq {
        if candidate.peer_pq_epoch_id.map_or(true, |cur| *eid > cur) {
            candidate.peer_pq_epoch_id = Some(*eid);
            candidate.peer_pq_ek = Some(PubBytes(ek.clone()));
        }
    }
    candidate.pending_pqxdh = None;
    candidate.has_received = true;
    candidate.peer_jid = sender_jid.to_string();
    candidate.peer_device_id = sender_device_id;

    *core = candidate;
    Ok((inner_pt, spqr_used))
}

fn push_secondary(session: &mut SessionState, old: RatchetCoreState) {
    session.secondary.push(old);
    if session.secondary.len() > MAX_SECONDARY_SESSIONS {
        let excess = session.secondary.len() - MAX_SECONDARY_SESSIONS;
        session.secondary.drain(0..excess);
    }
}

fn is_winner_for_tiebreak(
    own_jid: &str,
    own_dev: u32,
    peer_jid: &str,
    peer_dev: u32,
) -> bool {
    (own_jid, own_dev) < (peer_jid, peer_dev)
}

pub fn encrypt_messages(
    identity: &IdentityState,
    sessions_map_json: &str,
    own_jid: &str,
    plaintext_b64: &str,
    targets_json: &str,
) -> PqResult<EncryptOutput> {
    validate_jid(own_jid)?;
    if identity.own_jid != own_jid {
        return Err(PqError::InvalidInput(format!(
            "own_jid mismatch: state has {}, got {own_jid}",
            identity.own_jid
        )));
    }

    let mut sessions: BTreeMap<String, SessionState> = serde_json::from_str(sessions_map_json)
        .map_err(|e| PqError::InvalidInput(format!("invalid sessions_map_json: {e}")))?;
    let targets: Vec<TargetInput> = serde_json::from_str(targets_json)
        .map_err(|e| PqError::InvalidInput(format!("invalid targets_json: {e}")))?;

    if targets.is_empty() {
        return Err(PqError::InvalidInput("targets_json must not be empty".into()));
    }

    let (payload_b64, mut inner_plaintext): (Option<String>, Vec<u8>) = if plaintext_b64.is_empty() {
        (None, vec![0u8; 32])
    } else {
        let mut pt = b64_decode(plaintext_b64)?;
        let mut payload_key = random_bytes::<32>()?;
        let mut payload_nonce = random_bytes::<12>()?;
        let ad_out = outer_ad(own_jid, identity.device_id)?;
        let ct = aead_encrypt(&payload_key, &payload_nonce, &pt, &ad_out);
        pt.zeroize();
        let ct = match ct {
            Ok(c) => c,
            Err(e) => {
                payload_key.zeroize();
                payload_nonce.zeroize();
                return Err(e);
            }
        };

        let mut outer = Vec::with_capacity(12 + ct.len());
        outer.extend_from_slice(&payload_nonce);
        outer.extend_from_slice(&ct);
        let p_b64 = b64_encode(&outer);

        let mut inner = Vec::with_capacity(44);
        inner.extend_from_slice(&payload_key);
        inner.extend_from_slice(&payload_nonce);
        payload_key.zeroize();
        payload_nonce.zeroize();
        (Some(p_b64), inner)
    };

    let mut seen_keys = std::collections::BTreeSet::new();
    let mut envelopes = Vec::with_capacity(targets.len());
    let mut updated_sessions = BTreeMap::new();

    for target in targets {
        validate_jid(&target.jid)?;
        let key = format!("{}:{}", target.jid, target.device_id);
        if !seen_keys.insert(key.clone()) {
            inner_plaintext.zeroize();
            return Err(PqError::InvalidInput(format!("duplicate target {key}")));
        }
        let mut sess = sessions
            .remove(&key)
            .ok_or_else(|| PqError::Protocol(format!("missing session for {key}")))?;
        let (kex, envelope_b64) = match encrypt_core(identity, &mut sess.primary, &inner_plaintext) {
            Ok(res) => res,
            Err(e) => {
                inner_plaintext.zeroize();
                return Err(e);
            }
        };
        envelopes.push(EncryptedEnvelopeOut {
            jid: target.jid,
            device_id: target.device_id,
            kex,
            envelope_b64,
        });
        updated_sessions.insert(key, sess);
    }

    inner_plaintext.zeroize();

    Ok(EncryptOutput {
        payload_b64,
        envelopes,
        updated_sessions,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decrypt_message(
    identity: &mut IdentityState,
    session_opt: Option<SessionState>,
    own_jid: &str,
    sender_jid: &str,
    sender_device_id: u32,
    kex: &str,
    envelope_b64: &str,
    payload_b64_opt: Option<&str>,
) -> PqResult<DecryptOutput> {
    validate_jid(own_jid)?;
    validate_jid(sender_jid)?;
    if identity.own_jid != own_jid {
        return Err(PqError::InvalidInput(format!(
            "own_jid mismatch: state has {}, got {own_jid}",
            identity.own_jid
        )));
    }

    let raw_env = b64_decode(envelope_b64)?;
    let env = decode_envelope(&raw_env, kex)?;

    let (sess, mut inner_pt, pqxdh_used, spqr_ratchet_used, consumed_opk_id, consumed_pqopk_id, sender_fingerprint) =
        match env.pqxdh {
            None => {
                let mut sess = session_opt.ok_or_else(|| {
                    PqError::Protocol("cannot decrypt 'dr' message without existing session".into())
                })?;
                // Try primary first, then secondary fallback
                let primary_res = try_decrypt_with_core(
                    identity,
                    &mut sess.primary,
                    &env,
                    sender_jid,
                    sender_device_id,
                );
                match primary_res {
                    Ok((pt, spqr)) => {
                        let fp = sess.primary.peer_fingerprint.clone();
                        (sess, pt, false, spqr, None, None, fp)
                    }
                    Err(primary_err) => {
                        let mut found = None;
                        for idx in (0..sess.secondary.len()).rev() {
                            let old_nr = sess.secondary[idx].nr;
                            let old_dhr = sess.secondary[idx].dhr;
                            if let Ok((pt, spqr)) = try_decrypt_with_core(
                                identity,
                                &mut sess.secondary[idx],
                                &env,
                                sender_jid,
                                sender_device_id,
                            ) {
                                let fp = sess.secondary[idx].peer_fingerprint.clone();
                                let advanced = sess.secondary[idx].nr != old_nr
                                    || sess.secondary[idx].dhr != old_dhr;
                                found = Some((idx, pt, spqr, fp, advanced));
                                break;
                            }
                        }
                        match found {
                            Some((idx, pt, spqr, fp, advanced)) => {
                                if advanced || !sess.primary.has_received {
                                    let promoted = sess.secondary.remove(idx);
                                    let old_primary =
                                        core::mem::replace(&mut sess.primary, promoted);
                                    push_secondary(&mut sess, old_primary);
                                }
                                (sess, pt, false, spqr, None, None, fp)
                            }
                            None => return Err(primary_err),
                        }
                    }
                }
            }
            Some(ref hdr) => {
                if let Some(mut sess) = session_opt {
                    // Check if this EK_A already matches primary or a secondary session
                    if sess.primary.initial_pqxdh_ek == Some(hdr.ek_a_pk) {
                        let (pt, spqr) = try_decrypt_with_core(
                            identity,
                            &mut sess.primary,
                            &env,
                            sender_jid,
                            sender_device_id,
                        )?;
                        let fp = sess.primary.peer_fingerprint.clone();
                        (sess, pt, false, spqr, None, None, fp)
                    } else if let Some(sec_idx) = sess
                        .secondary
                        .iter()
                        .position(|s| s.initial_pqxdh_ek == Some(hdr.ek_a_pk))
                    {
                        let old_nr = sess.secondary[sec_idx].nr;
                        let old_dhr = sess.secondary[sec_idx].dhr;
                        let (pt, spqr) = try_decrypt_with_core(
                            identity,
                            &mut sess.secondary[sec_idx],
                            &env,
                            sender_jid,
                            sender_device_id,
                        )?;
                        let fp = sess.secondary[sec_idx].peer_fingerprint.clone();
                        let advanced = sess.secondary[sec_idx].nr != old_nr
                            || sess.secondary[sec_idx].dhr != old_dhr;
                        if advanced || !sess.primary.has_received {
                            let promoted = sess.secondary.remove(sec_idx);
                            let old_primary = core::mem::replace(&mut sess.primary, promoted);
                            push_secondary(&mut sess, old_primary);
                        }
                        (sess, pt, false, spqr, None, None, fp)
                    } else {
                        // Brand-new PQXDH handshake arriving on an existing session
                        let mut init_res = respond_pqxdh(
                            identity,
                            own_jid,
                            sender_jid,
                            sender_device_id,
                            hdr,
                            env.dh_pub,
                        )?;
                        let (pt, spqr) = try_decrypt_with_core(
                            identity,
                            &mut init_res.core,
                            &env,
                            sender_jid,
                            sender_device_id,
                        )?;
                        let fp = init_res.core.peer_fingerprint.clone();

                        // Simultaneous start tie-break:
                        // If our primary is an unconfirmed initiator session with the same peer
                        // identity keys and this is a normal message (not an explicit empty
                        // key-exchange / self-heal), the tie-break winner keeps its primary and
                        // archives the peer's initiator session in secondary.
                        // Explicit empty key-exchanges (`payload = None`) and peer identity
                        // resets always promote the new session to primary.
                        let is_explicit_kex = payload_b64_opt.is_none();
                        let same_identity = init_res.core.peer_ik_ed == sess.primary.peer_ik_ed
                            && init_res.core.peer_ik_x == sess.primary.peer_ik_x;
                        let simultaneous_unconfirmed = !is_explicit_kex
                            && same_identity
                            && sess.primary.pending_pqxdh.is_some()
                            && !sess.primary.has_received;
                        if simultaneous_unconfirmed
                            && is_winner_for_tiebreak(
                                own_jid,
                                identity.device_id,
                                sender_jid,
                                sender_device_id,
                            )
                        {
                            push_secondary(&mut sess, init_res.core);
                        } else {
                            let old_primary = core::mem::replace(&mut sess.primary, init_res.core);
                            push_secondary(&mut sess, old_primary);
                        }
                        (
                            sess,
                            pt,
                            true,
                            spqr,
                            init_res.consumed_opk_id,
                            init_res.consumed_pqopk_id,
                            fp,
                        )
                    }
                } else {
                    let mut init_res = respond_pqxdh(
                        identity,
                        own_jid,
                        sender_jid,
                        sender_device_id,
                        hdr,
                        env.dh_pub,
                    )?;
                    let (pt, spqr) = try_decrypt_with_core(
                        identity,
                        &mut init_res.core,
                        &env,
                        sender_jid,
                        sender_device_id,
                    )?;
                    let fp = init_res.core.peer_fingerprint.clone();
                    let sess = SessionState {
                        version: 1,
                        primary: init_res.core,
                        secondary: Vec::new(),
                    };
                    (
                        sess,
                        pt,
                        true,
                        spqr,
                        init_res.consumed_opk_id,
                        init_res.consumed_pqopk_id,
                        fp,
                    )
                }
            }
        };

    // Decrypt outer payload (or verify empty key-exchange marker) BEFORE consuming OPKs!
    let plaintext_b64 = match payload_b64_opt {
        None => {
            if inner_pt.len() != 32 || !inner_pt.iter().all(|&b| b == 0) {
                inner_pt.zeroize();
                return Err(PqError::CryptoFailure(
                    "empty payload stanza did not contain 32-byte zero marker".into(),
                ));
            }
            inner_pt.zeroize();
            None
        }
        Some(p_b64) => {
            if inner_pt.len() != 44 {
                inner_pt.zeroize();
                return Err(PqError::CryptoFailure(
                    "non-empty payload stanza missing 44-byte payload key+nonce".into(),
                ));
            }
            let mut p_key = [0u8; 32];
            let mut p_nonce = [0u8; 12];
            p_key.copy_from_slice(&inner_pt[..32]);
            p_nonce.copy_from_slice(&inner_pt[32..44]);
            inner_pt.zeroize();

            let outer_raw = b64_decode(p_b64)?;
            if outer_raw.len() < 12 + 16 {
                p_key.zeroize();
                p_nonce.zeroize();
                return Err(PqError::InvalidInput("outer payload too short".into()));
            }
            let (nonce_slice, ct_slice) = outer_raw.split_at(12);
            if nonce_slice != p_nonce {
                p_key.zeroize();
                p_nonce.zeroize();
                return Err(PqError::CryptoFailure(
                    "outer payload nonce mismatch with envelope".into(),
                ));
            }
            let ad_out = outer_ad(sender_jid, sender_device_id)?;
            let pt_res = aead_decrypt(&p_key, &p_nonce, ct_slice, &ad_out);
            p_key.zeroize();
            p_nonce.zeroize();
            let mut pt = pt_res?;
            let pt_b64 = b64_encode(&pt);
            pt.zeroize();
            Some(pt_b64)
        }
    };

    // Everything authenticated cleanly — consume one-time prekeys if used!
    if let Some(opk_id) = consumed_opk_id {
        if let Some(pos) = identity.opks.iter().position(|o| o.id == opk_id) {
            identity.opks.remove(pos);
        }
    }
    if let Some(pqopk_id) = consumed_pqopk_id {
        if let Some(pos) = identity.pqopks.iter().position(|p| p.id == pqopk_id) {
            identity.pqopks.remove(pos);
        }
    }

    Ok(DecryptOutput {
        plaintext_b64,
        identity_state: identity.clone(),
        session_state: sess,
        sender_fingerprint,
        pqxdh_used,
        spqr_ratchet_used,
        consumed_opk_id,
        consumed_pqopk_id,
    })
}
