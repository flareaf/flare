//! CPace wire vectors from draft-irtf-cfrg-cpace-21, Appendices A and B.3
//! (docs/guidelines/agents.md A5).

use flare_core::pake::{DSI, draft};

const PRS: &[u8] = b"Password";
const CI: &[u8] = b"\x0bA_initiator\x0bB_responder";
const SID_HEX: &str = "7e4b4791d6a8ef019b936c79fb7f2c57";
const GENERATOR_HEX: &str = "222b6b195fe84b1652badb6f6a3ae3d24341e7306967f0b8115b40d5698c7e56";

fn hex<const N: usize>(value: &str) -> [u8; N] {
    assert_eq!(value.len(), N * 2);
    std::array::from_fn(|i| u8::from_str_radix(&value[2 * i..2 * i + 2], 16).unwrap())
}

#[test]
fn cpace_lv_cat_and_transcript_match_the_draft() {
    // A.1.1: exercise the boundary where the LEB128 prefix grows.
    let data = [b'x'; 128];
    let encoded = draft::prepend_len(&data);
    assert_eq!(&encoded[..2], &[0x80, 0x01]);
    assert_eq!(&encoded[2..], &data);

    // A.1.4 and A.3.5.
    assert_eq!(
        draft::lv_cat(&[b"1234", b"5", b"", b"678"]).as_slice(),
        b"\x041234\x015\x00\x03678"
    );
    assert_eq!(
        draft::transcript_ir(b"123", b"PartyA", b"234", b"PartyB").as_slice(),
        b"\x03123\x06PartyA\x03234\x06PartyB"
    );
}

#[test]
fn cpace_generator_matches_b31() {
    let sid = hex::<16>(SID_HEX);
    let input = draft::generator_string(DSI, PRS, CI, &sid, 128);
    assert_eq!(input.len(), 170);
    assert_eq!(&input[..28], b"\x11CPaceRistretto255\x08Password\x64");
    assert_eq!(&input[28..128], &[0; 100]);
    assert_eq!(&input[128..154], b"\x18\x0bA_initiator\x0bB_responder\x10");
    assert_eq!(&input[154..], &sid);
    assert_eq!(
        draft::calculate_generator(PRS, CI, &sid),
        hex(GENERATOR_HEX)
    );
}

#[test]
fn cpace_messages_k_and_isk_match_b32_to_b35() {
    let generator = hex(GENERATOR_HEX);
    let a = hex("da3d23700a9e5699258aef94dc060dfda5ebb61f02a5ea77fad53f4ff0976d08");
    let b = hex("d2316b454718c35362d83d69df6320f38578ed5984651435e2949762d900b80d");
    let ya = draft::scalar_mult(&a, &generator).unwrap();
    let yb = draft::scalar_mult(&b, &generator).unwrap();
    assert_eq!(
        ya,
        hex("d6bac480f2c386c394efc7c47adb9925dcd2630b64f240c50f8d0eec482b9157")
    );
    assert_eq!(
        yb,
        hex("3ea7e0b19560d7c0b0f5734f63b955286dfa8232b5ebe63324e2d9e7433f7258")
    );

    let k = hex("80b69a8a76457ab6a4d7f887a4bf6b55a2f80ac19c333f917a05fc9887c8b40f");
    assert_eq!(draft::scalar_mult_vfy(&a, &yb), Some(k));
    assert_eq!(draft::scalar_mult_vfy(&b, &ya), Some(k));
    assert_eq!(
        draft::isk(&hex::<16>(SID_HEX), &k, &ya, b"ADa", &yb, b"ADb"),
        hex(concat!(
            "b69effbf61b51d56401c0f65601abe428de8206feaaf0e32198896dcae7b35cd2b",
            "38950a39dfd5d4a79164614c2984f7daa460b588c1e80c3fa2068af7900447"
        ))
    );
}

#[test]
fn cpace_scalar_mult_vfy_matches_b310_b311() {
    let scalar = hex("7cd0e075fa7955ba52c02759a6c90dbbfc10e6d40aea8d283e407d88cf538a05");
    let point = hex("2c3c6b8c4f3800e7aef6864025b4ed79bd599117e427c41bd47d93d654b4a51c");
    let product = hex("7c13645fe790a468f62c39beb7388e541d8405d1ade69d1778c5fe3e7f6b600e");
    assert_eq!(draft::scalar_mult(&scalar, &point), Some(product));
    assert_eq!(draft::scalar_mult_vfy(&scalar, &point), Some(product));

    // The draft returns G.I for these two inputs; Flare represents rejection as None.
    let malformed = hex("2b3c6b8c4f3800e7aef6864025b4ed79bd599117e427c41bd47d93d654b4a51c");
    assert_eq!(draft::scalar_mult_vfy(&scalar, &malformed), None);
    assert_eq!(draft::scalar_mult_vfy(&scalar, &[0; 32]), None);
    assert_eq!(draft::scalar_mult_vfy(&[0; 32], &point), None);
}
