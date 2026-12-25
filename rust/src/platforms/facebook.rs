use super::native::{login, Plan};

// 僅由 router 驗證過的 www.facebook.com/login.php 進入。
pub(super) fn facebook_main() -> Plan {
    login("facebook", "#email", "#pass")
}
