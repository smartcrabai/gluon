// Email OTP sign-in and login sessions of `gluon::auth::Auth`.
//
// Two browsers and one copied cookie, two mailboxes, and a clock in coarse ticks. Delivery and
// sign-in take two steps each, so that other requests can run between them. tests/auth_mbt.rs
// replays traces of `replayStep` against the production service and compares its answers and
// its stored data with this state.
module auth_session {
  type Challenge = { email: str, browser: str, attempts: int, expires: int }
  type Rate = { count: int, expires: int }
  type Login = { user: str, authenticated: int, seen: int }
  type SignIn = { browser: str, user: str, at: int }

  pure val BROWSERS = Set("laptop", "phone")
  // A cookie copied from a browser, already loaded by a request that is still running.
  pure val COPY = "copy"
  pure val COOKIES = Set("laptop", "phone", "copy")
  pure val EMAILS = Set("alice", "bob")

  pure val OTP_TTL = 3
  pure val MAX_ATTEMPTS = 2
  pure val RESEND_INTERVAL = 1
  pure val DESTINATION_LIMIT = 3
  pure val SOURCE_LIMIT = 5
  pure val RATE_WINDOW = 6
  pure val IDLE_TIMEOUT = 3
  pure val ABSOLUTE_TIMEOUT = 4

  pure val NO_RATE = { count: 0, expires: 0 }
  pure val NO_SIGN_IN = { browser: "", user: "", at: 0 }

  var now: int
  // Users that have signed in at least once, and whether they are enabled.
  var enabledUsers: str -> bool
  // Everything below that can expire is dropped at its deadline.
  var challenges: int -> Challenge
  var destinations: str -> Rate
  var source: Rate
  var resendAt: str -> int
  var logins: int -> Login
  // Number of the login a cookie refers to, 0 for none.
  var cookies: str -> int
  // Challenges whose email is being delivered.
  var sending: Set[int]
  // A verified sign-in whose login is not stored yet.
  var signIn: SignIn
  // How many challenges and logins there have been; their numbers count up from 1.
  var requests: int
  var signIns: int
  // Answer of the last request.
  var answer: str

  // Ghosts, used by the invariants only.
  var asked: int -> Challenge
  var failed: Set[int]
  var guesses: int -> int
  // Per successful verification: the challenge, the browser and the time.
  var used: List[{ challenge: int, browser: str, at: int }]
  // Logins that were logged out or replaced.
  var revoked: Set[int]
  // Per login: when it started and when it was last answered with its user.
  var startedAt: int -> int
  var activeAt: int -> int
  // Login, user and state behind the last answer that named a user from a cookie.
  var shown: { login: int, user: str, at: int, idleSince: int }

  pure val NOT_SHOWN = { login: 0, user: "", at: 0, idleSince: 0 }

  action init: bool = all {
    now' = 0, enabledUsers' = Map(), challenges' = Map(),
    destinations' = EMAILS.mapBy(_ => NO_RATE), source' = NO_RATE,
    resendAt' = EMAILS.mapBy(_ => 0), logins' = Map(), cookies' = COOKIES.mapBy(_ => 0),
    sending' = Set(), signIn' = NO_SIGN_IN, requests' = 0, signIns' = 0, answer' = "",
    asked' = Map(), failed' = Set(), guesses' = Map(), used' = [], revoked' = Set(),
    startedAt' = Map(), activeAt' = Map(), shown' = NOT_SHOWN,
  }

  pure def without(table: int -> a, gone: Set[int]): int -> a =
    table.keys().exclude(gone).mapBy(key => table.get(key))

  action sameOtp: bool = all {
    challenges' = challenges, destinations' = destinations, source' = source,
    resendAt' = resendAt, sending' = sending, requests' = requests, asked' = asked,
    failed' = failed, guesses' = guesses, used' = used,
  }
  action sameLogins: bool = all {
    enabledUsers' = enabledUsers, logins' = logins, cookies' = cookies, signIn' = signIn,
    signIns' = signIns, revoked' = revoked, startedAt' = startedAt, activeAt' = activeAt,
  }

  // ---- One-time codes

  def full(rate: Rate, limit: int): bool = rate.count >= limit
  def counted(rate: Rate): Rate =
    if (rate.count == 0) { count: 1, expires: now + RATE_WINDOW }
    else { ...rate, count: rate.count + 1 }

  // Stores a challenge that replaces the earlier one for the address, then starts delivery.
  action requestOtp(browser: str, email: str): bool = {
    val refused = or {
      full(source, SOURCE_LIMIT), full(destinations.get(email), DESTINATION_LIMIT),
      now < resendAt.get(email),
    }
    val n = requests + 1
    val challenge = { email: email, browser: browser, attempts: 0, expires: now + OTP_TTL }
    all {
      if (refused) all { sameOtp, answer' = "rate_limited" }
      else all {
        challenges' = challenges
          .without(challenges.keys().filter(k => challenges.get(k).email == email))
          .put(n, challenge),
        destinations' = destinations.set(email, counted(destinations.get(email))),
        source' = counted(source),
        resendAt' = resendAt.set(email, now + RESEND_INTERVAL),
        sending' = sending.union(Set(n)),
        requests' = n,
        asked' = asked.put(n, challenge),
        guesses' = guesses.put(n, 0),
        failed' = failed, used' = used,
        answer' = "sending",
      },
      sameLogins, now' = now, shown' = NOT_SHOWN,
    }
  }

  action delivered(challenge: int): bool = all {
    sending.contains(challenge),
    sending' = sending.exclude(Set(challenge)),
    answer' = "sent",
    challenges' = challenges, destinations' = destinations, source' = source,
    resendAt' = resendAt, requests' = requests, asked' = asked, failed' = failed,
    guesses' = guesses, used' = used, sameLogins, now' = now, shown' = NOT_SHOWN,
  }

  // The challenge is withdrawn; the request still counts towards the limits.
  action deliveryFails(challenge: int): bool = all {
    sending.contains(challenge),
    sending' = sending.exclude(Set(challenge)),
    challenges' = challenges.without(Set(challenge)),
    failed' = failed.union(Set(challenge)),
    answer' = "delivery_failed",
    destinations' = destinations, source' = source, resendAt' = resendAt, requests' = requests,
    asked' = asked, guesses' = guesses, used' = used, sameLogins, now' = now,
    shown' = NOT_SHOWN,
  }

  // ---- Sign-in

  // Cookies that stop working when the session behind `cookie` is deleted: the copy is a
  // session that was loaded earlier, so deleting the browser's session does not change it.
  def flushed(cookie: str): str -> int =
    COOKIES.mapBy(c =>
      if (c == cookie or (cookie == COPY and cookies.get(c) == cookies.get(COPY))) 0
      else cookies.get(c))

  // A correct code uses up the challenge and ends the browser's earlier login. The new login
  // is stored by `finishSignIn`.
  action verify(browser: str, challenge: int, correct: bool): bool = all {
    signIn == NO_SIGN_IN,
    now' = now, shown' = NOT_SHOWN, destinations' = destinations, source' = source,
    resendAt' = resendAt, sending' = sending, requests' = requests, asked' = asked,
    failed' = failed, signIns' = signIns, startedAt' = startedAt, activeAt' = activeAt,
    val open = and {
      challenges.keys().contains(challenge),
      challenges.get(challenge).browser == browser,
      challenges.get(challenge).attempts < MAX_ATTEMPTS,
    }
    if (not(open)) all {
      answer' = "invalid_otp", challenges' = challenges, guesses' = guesses, used' = used,
      enabledUsers' = enabledUsers, logins' = logins, cookies' = cookies, signIn' = signIn,
      revoked' = revoked,
    }
    else {
      val entry = challenges.get(challenge)
      val user = entry.email
      val blocked = enabledUsers.keys().contains(user) and not(enabledUsers.get(user))
      all {
        guesses' = guesses.setBy(challenge, g => g + 1),
        if (not(correct)) all {
          answer' = "invalid_otp",
          challenges' = challenges.set(challenge, { ...entry, attempts: entry.attempts + 1 }),
          used' = used, enabledUsers' = enabledUsers, logins' = logins, cookies' = cookies,
          signIn' = signIn, revoked' = revoked,
        }
        else if (blocked) all {
          answer' = "user_disabled", challenges' = challenges.without(Set(challenge)),
          used' = used, enabledUsers' = enabledUsers, logins' = logins, cookies' = cookies,
          signIn' = signIn, revoked' = revoked,
        }
        else all {
          answer' = "signing in",
          challenges' = challenges.without(Set(challenge)),
          used' = used.append({ challenge: challenge, browser: browser, at: now }),
          enabledUsers' = enabledUsers.put(user, true),
          logins' = logins.without(Set(cookies.get(browser))),
          revoked' = revoked.union(Set(cookies.get(browser))),
          cookies' = flushed(browser),
          signIn' = { browser: browser, user: user, at: now },
        },
      }
    },
  }

  def isLive(login: Login, time: int): bool = and {
    time < login.seen + IDLE_TIMEOUT, time < login.authenticated + ABSOLUTE_TIMEOUT,
  }

  action finishSignIn: bool = all {
    signIn != NO_SIGN_IN,
    signIn' = NO_SIGN_IN,
    sameOtp, now' = now, enabledUsers' = enabledUsers, revoked' = revoked, shown' = NOT_SHOWN,
    // The account can be disabled after the code was accepted.
    if (enabledUsers.get(signIn.user)) {
      val n = signIns + 1
      val login = { user: signIn.user, authenticated: signIn.at, seen: signIn.at }
      all {
        answer' = signIn.user,
        logins' = if (isLive(login, now)) logins.put(n, login) else logins,
        cookies' = cookies.set(signIn.browser, n),
        signIns' = n,
        startedAt' = startedAt.put(n, signIn.at),
        activeAt' = activeAt.put(n, signIn.at),
      }
    }
    else all {
      answer' = "user_disabled", logins' = logins, cookies' = cookies, signIns' = signIns,
      startedAt' = startedAt, activeAt' = activeAt,
    },
  }

  // ---- Sessions

  def busy(cookie: str): bool = signIn.browser == cookie

  action currentUser(cookie: str): bool = all {
    not(busy(cookie)),
    sameOtp, now' = now, enabledUsers' = enabledUsers, signIn' = signIn, signIns' = signIns,
    revoked' = revoked, startedAt' = startedAt,
    val n = cookies.get(cookie)
    if (logins.keys().contains(n) and enabledUsers.get(logins.get(n).user)) all {
      answer' = logins.get(n).user,
      logins' = logins.setBy(n, login => { ...login, seen: now }),
      cookies' = cookies,
      activeAt' = activeAt.set(n, now),
      shown' = { login: n, user: logins.get(n).user, at: now, idleSince: activeAt.get(n) },
    }
    else all {
      answer' = "anonymous", logins' = logins, activeAt' = activeAt, shown' = NOT_SHOWN,
      cookies' = if (n == 0) cookies else flushed(cookie),
    },
  }

  action logout(cookie: str): bool = all {
    not(busy(cookie)),
    logins' = logins.without(Set(cookies.get(cookie))),
    revoked' = revoked.union(Set(cookies.get(cookie))),
    cookies' = if (cookies.get(cookie) == 0) cookies else flushed(cookie),
    answer' = "logged out",
    sameOtp, now' = now, enabledUsers' = enabledUsers, signIn' = signIn, signIns' = signIns,
    startedAt' = startedAt, activeAt' = activeAt, shown' = NOT_SHOWN,
  }

  // A second request (or a thief) loads the same cookie.
  action copyCookie(browser: str): bool = all {
    not(busy(browser)), cookies.get(browser) != 0,
    cookies' = cookies.set(COPY, cookies.get(browser)),
    answer' = "",
    sameOtp, now' = now, enabledUsers' = enabledUsers, logins' = logins, signIn' = signIn,
    signIns' = signIns, revoked' = revoked, startedAt' = startedAt, activeAt' = activeAt,
    shown' = NOT_SHOWN,
  }

  // The request behind the copy saves its session, perhaps after the login has ended.
  action lateWrite: bool = all {
    cookies.get(COPY) != 0,
    answer' = "", sameOtp, sameLogins, now' = now, shown' = NOT_SHOWN,
  }

  // ---- Administration and time

  action setUserEnabled(email: str, allowed: bool): bool = all {
    enabledUsers.keys().contains(email),
    enabledUsers' = enabledUsers.set(email, allowed),
    answer' = "", sameOtp, now' = now, logins' = logins, cookies' = cookies, signIn' = signIn,
    signIns' = signIns, revoked' = revoked, startedAt' = startedAt, activeAt' = activeAt,
    shown' = NOT_SHOWN,
  }

  action cleanupExpired: bool = all {
    answer' = "", sameOtp, sameLogins, now' = now, shown' = NOT_SHOWN,
  }

  action advanceTime: bool = {
    val time = now + 1
    def left(rate: Rate): Rate = if (rate.expires <= time) NO_RATE else rate
    all {
      now' = time,
      challenges' = challenges.without(
        challenges.keys().filter(n => challenges.get(n).expires <= time)),
      destinations' = EMAILS.mapBy(email => left(destinations.get(email))),
      source' = left(source),
      logins' = logins.without(logins.keys().filter(n => not(isLive(logins.get(n), time)))),
      answer' = "",
      enabledUsers' = enabledUsers, resendAt' = resendAt, cookies' = cookies, sending' = sending,
      signIn' = signIn, requests' = requests, signIns' = signIns, asked' = asked,
      failed' = failed, guesses' = guesses, used' = used, revoked' = revoked,
      startedAt' = startedAt, activeAt' = activeAt, shown' = NOT_SHOWN,
    }
  }

  // ---- Steps

  action step: bool = {
    nondet browser = BROWSERS.oneOf()
    nondet cookie = COOKIES.oneOf()
    nondet email = EMAILS.oneOf()
    nondet challenge = 1.to(requests + 1).oneOf()
    nondet correct = Set(true, false).oneOf()
    nondet allowed = Set(true, false).oneOf()
    any {
      requestOtp(browser, email), delivered(challenge), deliveryFails(challenge),
      verify(browser, challenge, correct), finishSignIn, currentUser(cookie), logout(cookie),
      copyCookie(browser), lateWrite, setUserEnabled(email, allowed), cleanupExpired,
      advanceTime,
    }
  }

  // Same actions as `step`, with arguments that lead somewhere: codes are mostly entered in the
  // right browser, and a sign-in is mostly finished soon.
  action replayStep: bool = {
    nondet dice = 1.to(20).oneOf()
    if (signIn != NO_SIGN_IN and dice <= 12) any { finishSignIn }
    else if (dice <= 7 and signIn == NO_SIGN_IN and challenges.keys() != Set()) {
      nondet challenge = challenges.keys().oneOf()
      nondet correct = Set(true, true, false).oneOf()
      val browser = challenges.get(challenge).browser
      if (dice <= 1) {
        nondet other = BROWSERS.exclude(Set(browser)).oneOf()
        any { verifyElsewhere(other, challenge) }
      }
      else any { verifyHere(challenge, correct) }
    }
    else if (dice <= 9 and sending != Set()) {
      nondet challenge = sending.oneOf()
      any { delivered(challenge), delivered(challenge), deliveryFails(challenge) }
    }
    else if (dice == 10 and requests > 0 and signIn == NO_SIGN_IN) {
      nondet browser = BROWSERS.oneOf()
      nondet challenge = 1.to(requests).oneOf()
      nondet correct = Set(true, false).oneOf()
      any { verify(browser, challenge, correct) }
    }
    else if (dice <= 14) {
      nondet cookie = COOKIES.filter(c => cookies.get(c) != 0).oneOf()
      nondet browser = BROWSERS.filter(b => cookies.get(b) != 0).oneOf()
      any {
        currentUser(cookie), currentUser(cookie), currentUser(cookie), logout(cookie),
        copyCookie(browser), copyCookie(browser), lateWrite,
      }
    }
    else {
      nondet browser = BROWSERS.oneOf()
      nondet cookie = COOKIES.oneOf()
      nondet email = EMAILS.oneOf()
      nondet allowed = Set(true, false).oneOf()
      any {
        requestOtp(browser, email), requestOtp(browser, email), requestOtp(browser, email),
        advanceTime, advanceTime, advanceTime, setUserEnabled(email, allowed), cleanupExpired,
        currentUser(cookie), logout(cookie),
      }
    }
  }
  action verifyHere(challenge: int, correct: bool): bool =
    verify(challenges.get(challenge).browser, challenge, correct)
  action verifyElsewhere(browser: str, challenge: int): bool = verify(browser, challenge, true)

  // ---- Safety

  // A code signs in once, only in its browser, before it expires and before a newer request for
  // the address, and never after its delivery failed.
  val codeIsUsedOnce: bool = used.indices().forall(i => used.indices().forall(j =>
    used[i].challenge == used[j].challenge implies i == j))
  val codeIsBound: bool = used.indices().forall(i =>
    val challenge = asked.get(used[i].challenge)
    used[i].browser == challenge.browser and used[i].at < challenge.expires)
  val guessesAreLimited: bool = guesses.keys().forall(n => guesses.get(n) <= MAX_ATTEMPTS)
  val newestCodeOnly: bool = challenges.keys().forall(n => and {
    not(failed.contains(n)),
    asked.keys().forall(m => asked.get(m).email == asked.get(n).email implies m <= n),
  })
  // Whichever copy of the cookie asks: never after logout, replacement, disabling or a deadline.
  val answersAreAuthorized: bool = shown.login != 0 implies and {
    not(revoked.contains(shown.login)),
    enabledUsers.get(shown.user),
    shown.at < startedAt.get(shown.login) + ABSOLUTE_TIMEOUT,
    shown.at < shown.idleSince + IDLE_TIMEOUT,
  }
  val revokedStaysRevoked: bool = logins.keys().intersect(revoked) == Set()

  val safety: bool = and {
    codeIsUsedOnce, codeIsBound, guessesAreLimited, newestCodeOnly, answersAreAuthorized,
    revokedStaysRevoked,
  }

  // ---- Witnesses

  run copied_cookie_ends_with_the_login_test = init
    .then(requestOtp("laptop", "alice")).then(verify("laptop", 1, true)).then(finishSignIn)
    .then(copyCookie("laptop")).then(currentUser(COPY)).expect(answer == "alice")
    .then(logout("laptop")).then(lateWrite).then(currentUser(COPY))
    .expect(answer == "anonymous" and safety)

  run account_disabled_during_sign_in_test = init
    .then(requestOtp("laptop", "alice")).then(delivered(1))
    .then(verify("laptop", 1, true)).then(setUserEnabled("alice", false)).then(finishSignIn)
    .expect(answer == "user_disabled" and logins.keys() == Set() and safety)

  run late_delivery_failure_keeps_the_newer_code_test = init
    .then(requestOtp("laptop", "alice")).then(advanceTime).then(requestOtp("laptop", "alice"))
    .then(deliveryFails(1)).then(verify("laptop", 1, true)).expect(answer == "invalid_otp")
    .then(verify("laptop", 2, true)).expect(answer == "signing in" and safety)
}
