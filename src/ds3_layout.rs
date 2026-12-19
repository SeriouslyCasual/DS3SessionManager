//! Dark Souls III memory layout: AOB patterns and offsets, as data only.
//!
//! Everything version-specific for the game reader lives in this one file,
//! so a game patch means updating numbers here, not logic elsewhere.
//!
//! For game v1.15.2. Offsets are written as a pointer path, first offset
//! first.

/// A global game object found by an AOB scan of `DarkSoulsIII.exe`.
pub struct Base {
    pub name: &'static str,
    /// Pattern of the instruction that references the global.
    pub aob: &'static str,
    /// Bytes from the pattern's start to the instruction (usually 0).
    pub instr_offset: usize,
    /// Offset of the disp32 inside the instruction, and its length. For
    /// `48 8B 1D disp32` (mov reg,[rip+disp32]) that's 3 and 7.
    pub disp_at: usize,
    pub instr_len: usize,
}

const fn mov_rip(name: &'static str, aob: &'static str) -> Base {
    Base {
        name,
        aob,
        instr_offset: 0,
        disp_at: 3,
        instr_len: 7,
    }
}

/// Characters in the world (the session's player characters).
pub const WORLD_CHR_MAN: Base = mov_rip(
    "WorldChrMan",
    "48 8B 1D ?? ?? ?? 04 48 8B F9 48 85 DB ?? ?? 8B 11 85 D2 ?? ?? 8D",
);
/// Save-game data (includes the game's Recently Played With list).
pub const GAME_DATA_MAN: Base = mov_rip(
    "GameDataMan",
    "48 8B 05 ?? ?? ?? ?? 48 85 C0 ?? ?? 48 8B 40 ?? C3",
);
/// Game state (player counts, join method).
pub const GAME_MAN: Base = mov_rip("GameMan", "48 8B ?? ?? ?? ?? 04 89 48 28 C3");
/// Online session manager (the session role byte). The pattern matches
/// twice, both matches loading the same static (the reader accepts
/// several matches that agree on one target, `game::resolve`).
pub const SPRJ_SESSION_MANAGER: Base = mov_rip(
    "SprjSessionManager",
    "48 8B 0D ?? ?? ?? ?? 41 8B F9 49 8B F0 8B EA 48 85 C9 75 26",
);

/// The online session implementation that owns the game's block list
/// (`block_list`, `[[FrpgSessionManagerImp]+0x108]`). The pattern is a
/// `mov rax,[rip+disp32]` that then reads the byte at +0x118; it matches
/// once (`DarkSoulsIII.exe+0x4763f38` in v1.15.2). `[SprjSessionManager]
/// +0x10` holds the same object (the two chains agree, below).
///
/// A second, independent pattern for the same static, kept for a later
/// fallback (`Base` takes one pattern): `4C 8B 05 ?? ?? ?? ?? 4D 8B 88 78
/// 01 00 00 41 80 79 09 00 41 0F 94 C6` (also one match).
pub const FRPG_SESSION_MANAGER_IMP: Base = mov_rip(
    "FrpgSessionManagerImp",
    "48 8B 05 ?? ?? ?? ?? 45 32 F6 44 0F B6 B8 18 01 00 00 45 84 FF 74 ?? 40 0F B6 F7",
);

/// Bases every attach resolves (the monitor uses all of them).
pub const BASES: [&Base; 5] = [
    &WORLD_CHR_MAN,
    &GAME_DATA_MAN,
    &GAME_MAN,
    &SPRJ_SESSION_MANAGER,
    &FRPG_SESSION_MANAGER_IMP,
];

// ---------------------------------------------------------------------------
// Session role: [SprjSessionManager]+16C (byte)
// ---------------------------------------------------------------------------

/// 0 none, 1 creating, 2 create failed, 3 host, 4 joining, 5 join failed,
/// 6 client, 7 leaving, 8 leave failed.
pub const SESSION_STATE: u64 = 0x16C;

// ---------------------------------------------------------------------------
// The game's leave function: bool leave(SprjSessionManager* this)
// ---------------------------------------------------------------------------

/// How the `actions` build finds the game's own leave-session function
/// (`act leave`). Never a fixed address.
#[cfg(feature = "actions")]
pub mod leave {
    /// A call site: `mov rcx,[rip+disp32]` (the `SprjSessionManager`
    /// static) at +0, `call rel32` (the function) at +7, then `test al,al`.
    /// Two matches in the installed exe, one per byte-identical copy of the
    /// function; both load the same static.
    pub const CALL_SITE: &str = "48 8B 0D ?? ?? ?? ?? E8 ?? ?? ?? ?? 84 C0 74 ?? 48 8B 05 ?? ?? ?? ?? 48 8D 54 24 ?? 48 8B 48 10";
    /// The `mov rcx,[rip+disp32]` at the call site: disp32 at +3, 7 bytes.
    pub const LOAD_DISP_AT: usize = 3;
    pub const LOAD_LEN: usize = 7;
    /// The `call rel32` at the call site: at +7, rel32 at +1, 5 bytes.
    pub const CALL_AT: usize = 7;
    pub const CALL_DISP_AT: usize = 1;
    pub const CALL_LEN: usize = 5;
    /// The function's first bytes: `mov [rsp+10h],rbx; push rdi; sub
    /// rsp,20h; mov eax,[rcx+16Ch]`, i.e. it starts by reading the session
    /// state (`SESSION_STATE`). Both copies start this way.
    pub const PROLOGUE: &str = "48 89 5C 24 10 57 48 83 EC 20 8B 81 6C 01 00 00";
}

// ---------------------------------------------------------------------------
// Loading screen: [[[[WorldChrMan]+80]+1F90]+80]+C8 (i32) = -1
// ---------------------------------------------------------------------------

/// The local player's current animation, -1 during a loading screen.
/// `act status` shows it.
#[cfg(feature = "actions")]
pub mod loading {
    /// From `[WorldChrMan]` to the object: `[[[WorldChrMan]+80]+1F90]+80`.
    pub const CHAIN: [u64; 3] = [0x80, 0x1F90, 0x80];
    /// The animation field (i32) in that object.
    pub const ANIMATION: u64 = 0xC8;
    /// The animation value that means "loading".
    pub const LOADING: i32 = -1;
}

// ---------------------------------------------------------------------------
// Join method: [GameMan]+C54 (i32, signed)
// ---------------------------------------------------------------------------

/// How this player joined the current world: 0 = host, otherwise the
/// negated invasion type (signed, values 0 to -21). The game sets it
/// only while joining and resets it to 0 once in the other world
/// (`game::keep_join_method`).
pub const JOIN_METHOD: u64 = 0xC54;

// ---------------------------------------------------------------------------
// Special effects of this player: [[[GameDataMan]+10]+920]+8 = first node
// ---------------------------------------------------------------------------

/// The local player's special-effect list, a singly linked list.
pub mod sp_effect {
    /// From `[GameDataMan]` to the list object: `[[GameDataMan]+10]+920`.
    pub const LIST: [u64; 2] = [0x10, 0x920];
    /// `[list]+8`: the first node (0 = empty list).
    pub const HEAD: u64 = 0x8;
    /// Node fields: effect ID (i32) and the next node (u64, 0 = end).
    pub const ID: u64 = 0x60;
    pub const NEXT: u64 = 0x78;
    /// A walk stops after this many nodes (a cycle or a wrong offset).
    pub const MAX_NODES: usize = 256;
    /// Present while the game searches for a world to invade (the red eye
    /// orb icon).
    pub const SEARCHING_INVASION: i32 = 9200;
}

// ---------------------------------------------------------------------------
// Block list: [[base]+108] = the object that owns the game's copy of the
// accounts this account blocked on Steam
// ---------------------------------------------------------------------------

/// The game's block list. The owning object holds begin/end pointers to
/// packed ASCII: 16 lower-case hex characters per SteamID64, no
/// separator.
pub mod block_list {
    use super::Base;

    /// Object fields, from its start: +0x00 vtable (not checked: build
    /// specific), +0x08 begin (first byte of the list), +0x10 end (begin +
    /// 16 x count), +0x18 capacity end (begin + 16000), +0x20 a pointer
    /// into the module (unknown), +0x28 capacity (u32), +0x2C timer (f32,
    /// counts up), +0x30 refresh period (f32, seconds).
    pub const BEGIN: usize = 0x08;
    pub const END: usize = 0x10;
    pub const CAP_END: usize = 0x18;
    pub const CAPACITY_FIELD: usize = 0x28;
    pub const TIMER: usize = 0x2C;
    pub const PERIOD: usize = 0x30;
    /// Bytes of the object the reader copies. The list itself may follow
    /// directly (begin = object + 0x40), but begin is always read.
    pub const HEADER: usize = 0x40;
    /// End of the last field the reader uses (the period).
    pub const FIELDS_END: u64 = 0x34;

    /// Characters per account in the list.
    pub const ENTRY: usize = 16;
    /// Capacity in accounts (the field at +0x28; capacity end = begin +
    /// `ENTRY * CAPACITY`).
    pub const CAPACITY: u32 = 1000;
    /// The refresh period the game stores at +0x30, seconds.
    pub const PERIOD_S: f32 = 300.0;
    /// Slack allowed above the period for the timer (it may overshoot a
    /// little before the game resets it).
    pub const TIMER_SLACK_S: f32 = 5.0;
    /// Every individual account's SteamID64 starts with these hex digits.
    pub const ID_PREFIX: &[u8] = b"01100001";

    /// Where a candidate chain starts.
    pub enum Start {
        /// A global found by AOB pattern: the chain starts at the global
        /// pointer's own address.
        Base(&'static Base),
        /// A fixed offset in `DarkSoulsIII.exe`.
        Module(u64),
    }

    /// A pointer chain to the object: read the pointer at the start, then
    /// for each offset add it and read the next pointer
    /// (`Process::chain`). `via` names the candidate in diagnostics.
    pub struct Candidate {
        pub via: &'static str,
        pub start: Start,
        pub offsets: &'static [u64],
    }

    const fn from_base(via: &'static str, b: &'static Base, offsets: &'static [u64]) -> Candidate {
        Candidate {
            via,
            start: Start::Base(b),
            offsets,
        }
    }

    const fn fixed(via: &'static str, off: u64, offsets: &'static [u64]) -> Candidate {
        Candidate {
            via,
            start: Start::Module(off),
            offsets,
        }
    }

    /// Candidates in the order they are tried.
    ///
    /// First `[[exe+0x4763f38]+0x108]`, from that static's own pattern
    /// (`FRPG_SESSION_MANAGER_IMP`). Then the same object through the
    /// session manager, `[[[SprjSessionManager]+0x10]+0x108]` (the second
    /// fixed chain below starts at the `SprjSessionManager` static in this
    /// build). Then offset 0x108 from the other pattern-found bases
    /// (`BASES`).
    ///
    /// Then four fixed chains. These are v1.15.2 addresses, used only when
    /// no pattern-found base leads to a valid object; every candidate is
    /// validated before use (`game::decode_block_list`).
    pub const CANDIDATES: [Candidate; 10] = [
        from_base(
            "FrpgSessionManagerImp +0x108",
            &super::FRPG_SESSION_MANAGER_IMP,
            &[0x108],
        ),
        from_base(
            "SprjSessionManager +0x10 +0x108",
            &super::SPRJ_SESSION_MANAGER,
            &[0x10, 0x108],
        ),
        from_base("WorldChrMan +0x108", &super::WORLD_CHR_MAN, &[0x108]),
        from_base("GameDataMan +0x108", &super::GAME_DATA_MAN, &[0x108]),
        from_base("GameMan +0x108", &super::GAME_MAN, &[0x108]),
        from_base(
            "SprjSessionManager +0x108",
            &super::SPRJ_SESSION_MANAGER,
            &[0x108],
        ),
        fixed("DarkSoulsIII.exe+0x4763f38 +0x108", 0x476_3f38, &[0x108]),
        fixed(
            "DarkSoulsIII.exe+0x4796260 +0x10 +0x108",
            0x479_6260,
            &[0x10, 0x108],
        ),
        fixed("DarkSoulsIII.exe+0x475c1b0 +0x128", 0x475_c1b0, &[0x128]),
        fixed("DarkSoulsIII.exe+0x475ac38 +0x198", 0x475_ac38, &[0x198]),
    ];
}

// ---------------------------------------------------------------------------
// Current session: [[[WorldChrMan]+40]+38*slot] = PlayerIns (slot 1-5)
// ---------------------------------------------------------------------------

/// Pointer to the array of remote player characters, from `[WorldChrMan]`.
pub const SESSION_PLAYERS: u64 = 0x40;
/// Distance between slots in that array; slot `n` (1-5) is at `n * stride`.
pub const SESSION_SLOT_STRIDE: u64 = 0x38;
pub const SESSION_SLOTS: u64 = 5;

/// Fields of a player character (PlayerIns).
pub mod chr {
    pub const CHARACTER_TYPE: u64 = 0x70;
    pub const TEAM_TYPE: u64 = 0x74;
    /// Pointer to the player's game data (stats, name, gear).
    pub const GAME_DATA: u64 = 0x1FA0;
    /// Pointer to the player's network object, whose u64 at
    /// [`NET_HANDLE`] is the handle of the player's connection. Not
    /// counted as confirmed until `game_conn_ok` (`gameview.rs`).
    pub const NET: u64 = 0x1FD0;
    pub const NET_HANDLE: u64 = 0x8;
    /// Bytes read from [`GAME_DATA`] so that one read gives both pointers.
    pub const POINTERS_LEN: usize = (NET - GAME_DATA + 8) as usize;
}

// ---------------------------------------------------------------------------
// Connections: [[SprjSessionManager]+18] = the object holding the vector of
// the session's connections, [obj+68] begin, [obj+70] end
// ---------------------------------------------------------------------------

/// The game's own list of the session's connections, one entry per remote
/// player, each with the Steam ID of the account the connection is with and
/// a handle that the player's slot also holds (`chr::NET`). Every read
/// is validated (`game::decode_conn_vector`, `game::check_conn_entries`)
/// and the offsets count as confirmed on a game process only once a slot's
/// own ID agrees with its entry (`game_conn_ok`).
pub mod conn {
    /// `[SprjSessionManager]+0x18`: the connection object.
    pub const OBJECT: u64 = 0x18;
    /// Begin and end pointers of the vector (8-byte entry pointers).
    pub const BEGIN: u64 = 0x68;
    pub const END: u64 = 0x70;
    /// Entry fields: the connection's handle (u64) and the Steam ID of the
    /// account at the other end (binary u64).
    pub const ENTRY_HANDLE: u64 = 0x68;
    pub const ENTRY_STEAM_ID: u64 = 0xC8;
    /// The bytes of an entry read in one read: the handle to the Steam ID.
    pub const ENTRY_START: u64 = ENTRY_HANDLE;
    pub const ENTRY_LEN: usize = (ENTRY_STEAM_ID + 8 - ENTRY_START) as usize;
    /// A vector longer than this is not the list (a session has at most
    /// five remote players; the margin covers connections being set up or
    /// torn down).
    pub const MAX_ENTRIES: usize = 32;
    /// The high 32 bits of every ordinary individual account's SteamID64
    /// (universe 1, type 1, instance 1). An entry with any other value is
    /// ignored.
    pub const STANDARD_ID_HIGH: u32 = 0x0110_0001;
}

/// Fields of a player's game data (PlayerGameData). The same layout serves
/// session players and Recently Played With entries.
pub mod pgd {
    pub const HP: u64 = 0x18;
    pub const MAX_HP: u64 = 0x1C;
    pub const BASE_MAX_HP: u64 = 0x20;
    pub const MAX_FP: u64 = 0x2C;
    pub const MAX_STAMINA: u64 = 0x3C;
    pub const VIGOR: u64 = 0x44;
    pub const ATTUNEMENT: u64 = 0x48;
    pub const ENDURANCE: u64 = 0x4C;
    pub const STRENGTH: u64 = 0x50;
    pub const DEXTERITY: u64 = 0x54;
    pub const INTELLIGENCE: u64 = 0x58;
    pub const FAITH: u64 = 0x5C;
    pub const LUCK: u64 = 0x60;
    pub const VITALITY: u64 = 0x6C;
    pub const SOUL_LEVEL: u64 = 0x70;
    /// Character name, UTF-16, up to 16 characters.
    pub const NAME: u64 = 0x88;
    pub const NAME_CHARS: usize = 16;
    pub const GENDER: u64 = 0xAA;
    pub const REINFORCE_LV: u64 = 0xB3;
    pub const COVENANT: u64 = 0xF7;
    pub const INVADE_TYPE: u64 = 0xFC;
    /// Equipped item IDs (u32 each), in the game's slot order.
    pub const LEFT_HAND: [u64; 3] = [0x32C, 0x334, 0x33C];
    pub const RIGHT_HAND: [u64; 3] = [0x330, 0x338, 0x340];
    pub const HEAD: u64 = 0x35C;
    pub const CHEST: u64 = 0x360;
    pub const ARMS: u64 = 0x364;
    pub const LEGS: u64 = 0x368;
    pub const RINGS: [u64; 4] = [0x370, 0x374, 0x378, 0x37C];
    pub const COVENANT_ITEM: u64 = 0x380;
    /// The SteamID64 as the game stores it: 16 hex digits, UTF-16.
    pub const STEAM_ID_HEX: u64 = 0x7D8;
    /// NAT type, 0-3.
    pub const NAT_TYPE: u64 = 0x80C;

    /// The bytes the reader copies in one read: from the lowest field used
    /// (HP) to the end of the highest (NAT type), so every field above is
    /// decoded from one buffer (`game::decode_player_data`).
    pub const BLOCK_START: u64 = HP;
    pub const BLOCK_END: u64 = NAT_TYPE + 4;
    pub const BLOCK_LEN: usize = (BLOCK_END - BLOCK_START) as usize;
    /// The highest soul level the game allows (all attributes at 99); a
    /// session player outside 1 to this is a slot read mid-load, not a
    /// character.
    pub const SOUL_LEVEL_MAX: u32 = 802;
}

// ---------------------------------------------------------------------------
// Recently Played With: [[[GameDataMan]+18]+540+950*i] = PlayerGameData
// ---------------------------------------------------------------------------

pub const RECENT_CONTAINER: u64 = 0x18;
pub const RECENT_FIRST: u64 = 0x540;
pub const RECENT_STRIDE: u64 = 0x950;
/// Five entries (offsets 540, 540+950 ... 540+950*4).
pub const RECENT_ENTRIES: u64 = 5;

// ---------------------------------------------------------------------------
// Player counts: [GameMan]+offset
// ---------------------------------------------------------------------------

pub const PLAYER_COUNT: u64 = 0xD3C;
pub const PHANTOM_COUNT: u64 = 0xD28;
