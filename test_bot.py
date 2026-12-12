import os
import unittest
from unittest.mock import patch, MagicMock
from datetime import datetime, timezone, timedelta

# Тесты никогда не должны брать рабочий токен из .env и случайно писать в настоящий чат.
os.environ["BOT_TOKEN"] = "test-token"
import main

def reset_abl_cache():
    main.ABL_GAMES_CACHE = []
    main.ABL_GAMES_CACHE_TIME = 0.0
    main.ABL_TEAM_IDS = {}
    main.ABL_TEAM_IDS_TIME = 0.0

class TestAblBot(unittest.TestCase):
    def test_log_hides_telegram_token_in_network_exception(self):
        from io import StringIO

        output = StringIO()
        token = "123456789:synthetic-test-secret"
        error = ConnectionError(f"/bot{token}/getUpdates: Failed to resolve 'api.telegram.org'")
        with patch.object(main, "TOKEN", token):
            main.safe_print("Сбой сети:", error, file=output)

        self.assertNotIn(token, output.getvalue())
        self.assertIn("/getUpdates: Failed to resolve 'api.telegram.org'", output.getvalue())

    def test_commands_do_not_log_private_arguments(self):
        from io import StringIO
        with patch("sys.stdout", new_callable=StringIO) as out, patch("main.send_msg"):
            main.process_message({"text": "/help private-argument", "chat": {"id": 123}})
        self.assertNotIn("private-argument", out.getvalue())

    def test_railway_needs_a_persistent_volume_before_starting(self):
        with patch.dict(os.environ, RAILWAY_PROJECT_ID="test", RAILWAY_VOLUME_MOUNT_PATH=""), \
             patch("main.threading.Thread", side_effect=AssertionError("started without storage")), \
             patch("main.safe_print") as log:
            main.run_bot()
        self.assertIn("RAILWAY_VOLUME_MOUNT_PATH", log.call_args.args[0])

    def setUp(self):
        reset_abl_cache()
        self.mock_config = {}
        def _save(cfg):
            self.mock_config.clear()
            self.mock_config.update(cfg)
        self.patcher_load = patch("main.load_chats_config", side_effect=lambda: dict(self.mock_config))
        self.patcher_save = patch("main.save_chats_config", side_effect=_save)
        self.mock_load = self.patcher_load.start()
        self.mock_save = self.patcher_save.start()

    def tearDown(self):
        self.patcher_load.stop()
        self.patcher_save.stop()

    # --- 1. Next game fetching & formatting (Timezone and Form) ---

    @patch("main.http_get")
    def test_fetch_next_game_home_team_and_timezone(self, mock_get):
        # 12:00 UTC должно стать 15:00 МСК (+3 часа) без zoneinfo
        mock_resp = MagicMock(status_code=200, headers={})
        mock_resp.json.return_value = [
            {
                "id": 101,
                "status": "open",
                "team": {"name": "БК Путилково"},
                "competitor_team": {"name": "Соперник"},
                "tournament": {"name": "Москвич"},
                "tournament_tour": 1,
                "tournament_court": {"name": "Зал 1"},
                "location": "Москва",
                "datetime": "2030-10-18T12:00:00Z"
            }
        ]
        mock_get.return_value = mock_resp

        game_id, text = main.fetch_next_game("БК Путилково")
        self.assertEqual(game_id, 101)
        self.assertIn("БК Путилково — Соперник", text)
        self.assertIn("⚪️ СВЕТЛАЯ", text)
        self.assertIn("18.10.2030 в 15:00 (МСК)", text)

    @patch("main.http_get")
    def test_fetch_next_game_away_team(self, mock_get):
        mock_resp = MagicMock(status_code=200, headers={})
        mock_resp.json.return_value = [
            {
                "id": 102,
                "status": "open",
                "team": {"name": "Хозяева"},
                "competitor_team": {"name": "БК Путилково"},
                "tournament": {"name": "Лига 1"},
                "datetime": "2030-10-18T16:30:00Z"
            }
        ]
        mock_get.return_value = mock_resp

        game_id, text = main.fetch_next_game("БК Путилково")
        self.assertEqual(game_id, 102)
        self.assertIn("⚫️ ЧЁРНАЯ", text)
        self.assertIn("18.10.2030 в 19:30 (МСК)", text)

    @patch("main.http_get")
    def test_fetch_next_game_smart_match_hd_x_sever(self, mock_get):
        # Точный кейс пользователя: запрос 'HD X Север' при базе с 'HDXСЕВЕР' и турниром 'PURE'
        mock_resp = MagicMock(status_code=200, headers={})
        mock_resp.json.return_value = [
            {
                "id": 163799,
                "status": "open",
                "team": {"name": "HDXСЕВЕР"},
                "competitor_team": {"name": "Пиратская Руда"},
                "tournament": {"name": "PURE"},
                "datetime": "2030-10-17T14:00:00Z",
                "location": "Волгоградский пр-т"
            }
        ]
        mock_get.return_value = mock_resp

        # Проверяем запрос без дивизиона
        game_id, text = main.fetch_next_game("HD X Север")
        self.assertEqual(game_id, 163799)
        self.assertIn("HDXСЕВЕР — Пиратская Руда", text)
        self.assertIn("⚪️ СВЕТЛАЯ", text)

        # Проверяем запрос с дивизионом через пайп
        game_id2, text2 = main.fetch_next_game("HD X Север", "PURE")
        self.assertEqual(game_id2, 163799)

        # Проверяем запрос с дивизионом в скобках
        game_id3, text3 = main.fetch_next_game("HD X Север (PURE)")
        self.assertEqual(game_id3, 163799)

        # Проверяем с русской буквой Х вместо английской X
        game_id4, text4 = main.fetch_next_game("HD \u0445 Север")
        self.assertEqual(game_id4, 163799)

    def test_parse_team_and_division(self):
        self.assertEqual(main.parse_team_and_division("HD X Север | PURE"), ("HD X Север", "PURE"))
        self.assertEqual(main.parse_team_and_division("HD X Север (PURE)"), ("HD X Север", "PURE"))
        self.assertEqual(main.parse_team_and_division("HD X Север [PURE]"), ("HD X Север", "PURE"))
        self.assertEqual(main.parse_team_and_division("БК Путилково"), ("БК Путилково", ""))
        self.assertEqual(main.parse_team_and_division(""), ("", ""))

    def test_match_text_comprehensive(self):
        # Пробелы и регистр
        self.assertTrue(main.match_text("HD X Север", "HDXСЕВЕР"))
        self.assertTrue(main.match_text("hdxсевер", "HD X Север"))
        self.assertTrue(main.match_text("HDX", "HDXСЕВЕР"))
        self.assertTrue(main.match_text("Север", "HDXСЕВЕР"))
        # Русская 'х' vs латинская 'x'
        self.assertTrue(main.match_text("HD \u0445 Север", "HDXСЕВЕР"))
        # Транслитерация
        self.assertTrue(main.match_text("hd x sever", "HDxSEVER WOMEN"))
        self.assertTrue(main.match_text("HD X Север", "HDxSEVER WOMEN"))
        # Префикс БК и тире/кавычки
        self.assertTrue(main.match_text("БК Путилково", "БК Путилково"))
        self.assertTrue(main.match_text("Путилково", "БК Путилково"))
        self.assertTrue(main.match_text("БК Путилково", "Путилково"))
        self.assertTrue(main.match_text("Спартак-2", "Спартак 2"))
        self.assertTrue(main.match_text("Пиратская руда", "Пиратская Руда"))
        # Отрицательные тесты (не должно быть ложных срабатываний)
        self.assertFalse(main.match_text("ЦСКА", "Спартак"))
        self.assertFalse(main.match_text("Путилково", "HDXСЕВЕР"))
        self.assertFalse(main.match_text("а", "Спартак"))
        self.assertFalse(main.match_text("бк", "Спартак"))

    @patch("main.http_get")
    def test_fetch_next_game_no_games(self, mock_get):
        mock_resp = MagicMock(status_code=200, headers={})
        mock_resp.json.return_value = []
        mock_get.return_value = mock_resp

        game_id, text = main.fetch_next_game("Неизвестная Команда")
        self.assertIsNone(game_id)
        self.assertIn("Пока нет открытых назначенных игр", text)

    def test_fetch_next_game_empty_team_name(self):
        # Пустое название команды не должно матчить случайные игры
        game_id, text = main.fetch_next_game("")
        self.assertIsNone(game_id)
        self.assertIn("укажите название команды", text)

    @patch("main.http_get")
    def test_fetch_next_game_network_error(self, mock_get):
        mock_get.side_effect = Exception("Connection timeout")
        game_id, text = main.fetch_next_game("БК Путилково")
        self.assertIsNone(game_id)
        self.assertIn("Не удалось получить данные о расписании ABL", text)

    @patch("main.http_get")
    def test_fetch_schedule_success(self, mock_get):
        mock_resp = MagicMock(status_code=200, headers={})
        mock_resp.json.return_value = [
            {
                "id": 101,
                "status": "closed",
                "team": {"name": "БК Путилково"},
                "competitor_team": {"name": "Старый Соперник"},
                "team_score": 75,
                "competitor_team_score": 68,
                "datetime": "2026-10-01T12:00:00Z"
            },
            {
                "id": 102,
                "status": "open",
                "team": {"name": "БК Путилково"},
                "competitor_team": {"name": "Новый Соперник"},
                "datetime": "2030-10-25T12:00:00Z"
            }
        ]
        mock_get.return_value = mock_resp

        text = main.fetch_schedule("БК Путилково")
        self.assertIn("Календарь матчей ABL для БК Путилково", text)
        self.assertIn("75:68", text)
        self.assertIn("Новый Соперник", text)

    def test_fetch_schedule_empty_team_name(self):
        text = main.fetch_schedule("")
        self.assertIn("укажите название команды", text)

    @patch("main.http_get")
    def test_fetch_schedule_missing_datetime(self, mock_get):
        # Игра без объявленной даты должна выводить "Дата уточняется", а не 0001 год
        mock_resp = MagicMock(status_code=200, headers={})
        mock_resp.json.return_value = [
            {
                "id": 103,
                "status": "open",
                "team": {"name": "БК Путилково"},
                "competitor_team": {"name": "Соперник 3"},
                "datetime": None
            }
        ]
        mock_get.return_value = mock_resp

        text = main.fetch_schedule("БК Путилково")
        self.assertIn("Дата уточняется", text)
        self.assertNotIn("01.01 в 03:00", text)

    # --- 2. Command handling (/start, /help, /game, /schedule, etc.) ---

    @patch("main.send_msg")
    def test_command_start_help_private(self, mock_send):
        for cmd in ["/start", "/help"]:
            msg = {
                "text": cmd,
                "chat": {"id": 12345, "type": "private"},
                "from": {"id": 12345}
            }
            main.process_message(msg)
            self.assertIn("Привет!", mock_send.call_args[0][1])

    @patch("main.send_msg")
    def test_command_start_help_group_configured_and_unconfigured(self, mock_send):
        # 1. Ненастроенная группа
        msg = {
            "text": "/start",
            "chat": {"id": -100888, "type": "group"},
            "from": {"id": 123}
        }
        main.process_message(msg)
        self.assertIn("пока не настроена отдельная команда", mock_send.call_args[0][1])

        # 2. Настроенная группа
        self.mock_config["-100888"] = {"team": "Химки", "division": "Див 1"}
        main.process_message(msg)
        self.assertIn("Этот чат настроен на команду: *Химки*", mock_send.call_args[0][1])

    @patch("main.send_msg")
    @patch("main.fetch_next_game")
    def test_command_game_default(self, mock_fetch, mock_send):
        mock_fetch.return_value = (999, "Ближайшая игра: БК Путилково")
        msg = {
            "text": "/game",
            "chat": {"id": 12345, "type": "private"},
            "from": {"id": 12345}
        }
        main.process_message(msg)
        mock_fetch.assert_called_with("БК Путилково", "")
        mock_send.assert_called_with("12345", "Ближайшая игра: БК Путилково")

    @patch("main.send_msg")
    @patch("main.fetch_next_game")
    def test_command_game_with_team_query(self, mock_fetch, mock_send):
        mock_fetch.return_value = (999, "Игра команды Спартак")
        msg = {
            "text": "/game Спартак",
            "chat": {"id": 12345, "type": "private"},
            "from": {"id": 12345}
        }
        main.process_message(msg)
        mock_fetch.assert_called_with("Спартак", "")

    @patch("main.send_msg")
    @patch("main.fetch_next_game")
    def test_command_game_with_pipe_division(self, mock_fetch, mock_send):
        mock_fetch.return_value = (999, "Игра Спартак Дивизион 1")
        msg = {
            "text": "/game Спартак | Дивизион 1",
            "chat": {"id": 12345, "type": "private"},
            "from": {"id": 12345}
        }
        main.process_message(msg)
        mock_fetch.assert_called_with("Спартак", "Дивизион 1")

    @patch("main.send_msg")
    @patch("main.fetch_next_game")
    def test_command_game_with_empty_pipe(self, mock_fetch, mock_send):
        # /game | должен безопасно использовать команду по умолчанию
        mock_fetch.return_value = (999, "Игра БК Путилково")
        msg = {
            "text": "/game |",
            "chat": {"id": 12345, "type": "private"},
            "from": {"id": 12345}
        }
        main.process_message(msg)
        mock_fetch.assert_called_with("БК Путилково", "")

    @patch("main.send_msg")
    @patch("main.fetch_next_game")
    def test_command_game_with_bot_mention(self, mock_fetch, mock_send):
        mock_fetch.return_value = (999, "Игра Спартак")
        msg = {
            "text": "/game@abl_basket_bot Спартак",
            "chat": {"id": -100999, "type": "group"},
            "from": {"id": 111}
        }
        main.process_message(msg)
        mock_fetch.assert_called_with("Спартак", "")

    @patch("main.send_msg")
    @patch("main.fetch_next_game")
    def test_command_game_mention_without_args(self, mock_fetch, mock_send):
        self.mock_config["-100999"] = {"team": "Моя Команда", "division": ""}
        mock_fetch.return_value = (999, "Игра Моя Команда")
        msg = {
            "text": "/game@abl_basket_bot",
            "chat": {"id": -100999, "type": "group"},
            "from": {"id": 111}
        }
        main.process_message(msg)
        mock_fetch.assert_called_with("Моя Команда", "")

    @patch("main.send_msg")
    @patch("main.fetch_next_game")
    def test_command_abl_alias(self, mock_fetch, mock_send):
        mock_fetch.return_value = (999, "Игра ABL")
        msg = {
            "text": "/abl ЦСКА",
            "chat": {"id": 12345, "type": "private"},
            "from": {"id": 12345}
        }
        main.process_message(msg)
        mock_fetch.assert_called_with("ЦСКА", "")

    @patch("main.send_msg")
    def test_command_mlbl_cross_info(self, mock_send):
        msg = {
            "text": "/mlbl",
            "chat": {"id": 12345, "type": "private"},
            "from": {"id": 12345}
        }
        main.process_message(msg)
        mock_send.assert_called_once()
        self.assertIn("Этот бот предназначен для лиги ABL", mock_send.call_args[0][1])

    @patch("main.send_msg")
    @patch("main.fetch_schedule")
    def test_command_schedule(self, mock_fetch_sched, mock_send):
        mock_fetch_sched.return_value = "Календарь матчей"
        msg = {
            "text": "/schedule БК Путилково",
            "chat": {"id": 12345, "type": "private"},
            "from": {"id": 12345}
        }
        main.process_message(msg)
        mock_fetch_sched.assert_called_with("БК Путилково", "")
        mock_send.assert_called_with("12345", "Календарь матчей")

    # --- 3. Non-slash message filtering ---

    @patch("main.send_msg")
    def test_ignore_plain_text_messages(self, mock_send):
        for plain in ["игра", "форма", "привет бот", "расписание на завтра", "11.10"]:
            msg = {
                "text": plain,
                "chat": {"id": 12345, "type": "group"},
                "from": {"id": 12345}
            }
            main.process_message(msg)
        mock_send.assert_not_called()

    @patch("main.send_msg")
    def test_ignore_non_text_messages(self, mock_send):
        msg = {
            "photo": [{"file_id": "123"}],
            "chat": {"id": 12345, "type": "group"},
            "from": {"id": 12345}
        }
        main.process_message(msg)
        mock_send.assert_not_called()

    # --- 4. Admin permission checks & message deletion logic ---

    @patch("main.send_msg")
    @patch("main.delete_later")
    @patch("main.is_group_admin", return_value=False)
    def test_set_rejected_for_non_admin_in_group(self, mock_admin, mock_delete, mock_send):
        mock_send.return_value = 555
        msg = {
            "message_id": 444,
            "text": "/set Химки",
            "chat": {"id": -100555, "type": "group"},
            "from": {"id": 999}
        }
        main.process_message(msg)
        mock_send.assert_called_with("-100555", "⛔️ Только администратор этой группы может настраивать или менять команду.")
        mock_delete.assert_called_once_with("-100555", [555, 444], delay=1.5)
        self.assertNotIn("-100555", self.mock_config)

    @patch("main.send_msg")
    @patch("main.is_group_admin", return_value=True)
    def test_set_allowed_for_admin_in_group(self, mock_admin, mock_send):
        msg = {
            "message_id": 444,
            "text": "/set Химки | Первый дивизион",
            "chat": {"id": -100555, "type": "group"},
            "from": {"id": 999}
        }
        main.process_message(msg)
        self.assertIn("-100555", self.mock_config)
        self.assertEqual(self.mock_config["-100555"]["team"], "Химки")
        self.assertNotIn("division", self.mock_config["-100555"])

    @patch("main.send_msg")
    @patch("main.fetch_next_game", return_value=(None, "Нет ближайших игр"))
    def test_sender_chat_none_does_not_crash(self, mock_fetch, mock_send):
        # Критичный тест: sender_chat: None не должен вызывать AttributeError
        msg = {
            "message_id": 100,
            "text": "/game",
            "chat": {"id": -100555, "type": "supergroup"},
            "sender_chat": None,
            "from": {"id": 123}
        }
        main.process_message(msg)
        mock_send.assert_called_once()

    @patch("main.send_msg")
    def test_anonymous_admin_allowed_in_group(self, mock_send):
        # Анонимный администратор шлет от имени чата (sender_chat.id == chat.id)
        msg = {
            "message_id": 101,
            "text": "/set Рубин",
            "chat": {"id": -100555, "type": "supergroup"},
            "sender_chat": {"id": -100555},
            "from": None
        }
        main.process_message(msg)
        self.assertIn("-100555", self.mock_config)
        self.assertEqual(self.mock_config["-100555"]["team"], "Рубин")

    @patch("main.send_msg")
    def test_channel_post_allowed(self, mock_send):
        # В канале сообщения отправляют только администраторы
        msg = {
            "message_id": 102,
            "text": "/set Динамо",
            "chat": {"id": -100777, "type": "channel"},
            "from": None
        }
        main.process_message(msg)
        self.assertIn("-100777", self.mock_config)
        self.assertEqual(self.mock_config["-100777"]["team"], "Динамо")

    @patch("main.send_msg")
    @patch("main.is_group_admin", return_value=True)
    def test_unset_command(self, mock_admin, mock_send):
        self.mock_config["-100555"] = {"team": "Химки", "division": ""}
        msg = {
            "text": "/unset",
            "chat": {"id": -100555, "type": "group"},
            "from": {"id": 999}
        }
        main.process_message(msg)
        self.assertNotIn("-100555", self.mock_config)
        self.assertIn("удалена", mock_send.call_args[0][1])

    # --- 5. Message deletion logic tests (delete_msg & delete_later) ---

    @patch("main.http_post")
    def test_delete_msg_success_and_failure(self, mock_post):
        mock_resp_ok = MagicMock()
        mock_resp_ok.json.return_value = {"ok": True}
        mock_post.return_value = mock_resp_ok

        main.delete_msg("12345", 555)
        mock_post.assert_called_with(
            f"https://api.telegram.org/bot{main.TOKEN}/deleteMessage",
            json={"chat_id": "12345", "message_id": 555},
            timeout=main.TG_TIMEOUT
        )

        # Проверка безопасного перехвата сетевой ошибки
        mock_post.side_effect = Exception("Network error")
        try:
            main.delete_msg("12345", 555)
        except Exception:
            self.fail("delete_msg threw an uncaught exception on network error")

    @patch("main.delete_msg")
    @patch("main.http_post")
    def test_delete_later_batch_success(self, mock_post, mock_del_msg):
        # deleteMessages успешен -> поштучное удаление не вызывается
        mock_resp = MagicMock()
        mock_resp.json.return_value = {"ok": True}
        mock_post.return_value = mock_resp

        # Тестируем worker напрямую без задержки
        with patch("main.threading.Thread") as mock_thread:
            main.delete_later("12345", [10, 20, "30", None], delay=0)
            mock_thread.assert_called_once()
            worker = mock_thread.call_args[1]["target"]
            worker()

        mock_post.assert_called_once_with(
            f"https://api.telegram.org/bot{main.TOKEN}/deleteMessages",
            json={"chat_id": "12345", "message_ids": [10, 20, 30]},
            timeout=main.TG_TIMEOUT
        )
        mock_del_msg.assert_not_called()

    @patch("main.delete_msg")
    @patch("main.http_post")
    def test_delete_later_fallback_to_individual(self, mock_post, mock_del_msg):
        # deleteMessages вернул ok: False -> фолбэк на delete_msg для каждого id
        mock_resp_fail = MagicMock()
        mock_resp_fail.json.return_value = {"ok": False, "description": "Not allowed"}
        mock_post.return_value = mock_resp_fail

        with patch("main.threading.Thread") as mock_thread:
            with patch("time.sleep"):
                main.delete_later("12345", [10, 20], delay=0)
                worker = mock_thread.call_args[1]["target"]
                worker()

        self.assertEqual(mock_del_msg.call_count, 2)
        mock_del_msg.assert_any_call("12345", 10)
        mock_del_msg.assert_any_call("12345", 20)

    # --- 6. Edge cases & Markdown fallback ---

    @patch("main.send_msg")
    def test_just_slash_and_unknown_command(self, mock_send):
        for raw in ["/", "/   ", "/unknown_command", "/xyz 123"]:
            msg = {
                "text": raw,
                "chat": {"id": 12345, "type": "private"},
                "from": {"id": 12345}
            }
            main.process_message(msg)
        mock_send.assert_not_called()

    @patch("main.send_msg")
    def test_set_without_arguments(self, mock_send):
        msg = {
            "text": "/set",
            "chat": {"id": 12345, "type": "private"},
            "from": {"id": 12345}
        }
        main.process_message(msg)
        self.assertIn("Укажите команду", mock_send.call_args[0][1])

    @patch("main.http_post")
    def test_send_msg_markdown_fallback(self, mock_post):
        mock_resp_fail = MagicMock()
        mock_resp_fail.json.return_value = {"ok": False, "description": "Bad Request: can't parse entities"}
        mock_resp_ok = MagicMock()
        mock_resp_ok.json.return_value = {"ok": True, "result": {"message_id": 9999}}
        mock_post.side_effect = [mock_resp_fail, mock_resp_ok]

        mid = main.send_msg("12345", "Текст с *незакрытой звездочкой")
        self.assertEqual(mid, 9999)
        self.assertEqual(mock_post.call_count, 2)
        self.assertNotIn("parse_mode", mock_post.call_args_list[1][1]["json"])

class TestAblResilience(unittest.TestCase):
    def setUp(self):
        import tempfile
        self.test_dir = tempfile.mkdtemp()
        self.orig_chats_file = main.CHATS_FILE
        main.CHATS_FILE = os.path.join(self.test_dir, "test_chats.json")
        reset_abl_cache()

    def tearDown(self):
        import shutil
        main.CHATS_FILE = self.orig_chats_file
        shutil.rmtree(self.test_dir, ignore_errors=True)

    def test_atomic_json_save_and_backup_recovery(self):
        # 1. Обычное сохранение и чтение
        test_data = {"12345": {"team": "БК Путилково", "enabled": True}}
        main.save_chats_config(test_data)
        loaded = main.load_chats_config()
        self.assertEqual(loaded, test_data)

        # 2. Повторное сохранение создает .bak
        test_data["12345"]["division"] = "Дивизион 1"
        main.save_chats_config(test_data)
        self.assertTrue(os.path.exists(main.CHATS_FILE + ".bak"))

        # 3. Повреждаем основной файл (битый JSON)
        with open(main.CHATS_FILE, "w", encoding="utf-8") as f:
            f.write("{ broken json ...")

        # Должен автоматически восстановиться из .bak!
        recovered = main.load_chats_config()
        self.assertIn("12345", recovered)
        self.assertEqual(recovered["12345"]["team"], "БК Путилково")

    @patch("main.time.sleep")
    @patch("main.http_post")
    def test_send_msg_429_retry_after(self, mock_post, mock_sleep):
        resp_429 = MagicMock()
        resp_429.status_code = 429
        resp_429.json.return_value = {"ok": False, "error_code": 429, "parameters": {"retry_after": 2}}

        resp_ok = MagicMock()
        resp_ok.status_code = 200
        resp_ok.json.return_value = {"ok": True, "result": {"message_id": 777}}

        mock_post.side_effect = [resp_429, resp_ok]

        mid = main.send_msg("12345", "Привет")
        self.assertEqual(mid, 777)
        mock_sleep.assert_called_with(3.0)  # retry_after + 1.0

    @patch("main.http_post")
    def test_send_msg_403_kicked_disables_chat(self, mock_post):
        main.save_chats_config({"99999": {"team": "БК Путилково", "enabled": True}})

        resp_403 = MagicMock()
        resp_403.status_code = 403
        resp_403.json.return_value = {
            "ok": False,
            "error_code": 403,
            "description": "Forbidden: bot was kicked from the supergroup chat"
        }
        mock_post.return_value = resp_403

        mid = main.send_msg("99999", "Тестовое сообщение")
        self.assertIsNone(mid)

        cfg = main.load_chats_config()
        self.assertFalse(cfg["99999"]["enabled"])

    @patch("main.send_poll")
    @patch("main.send_msg")
    def test_monitor_loop_does_not_send_timed_reminders(self, mock_send, mock_poll):
        main.save_chats_config({"12345": {
            "team": "БК Путилково", "last_game_id": 1002,
            "reminded_stages": ["1001:announced", "1001:poll", "1002:announced", "1002:poll"],
        }})
        with patch("main.fetch_raw_abl_games", return_value=[_game(1001, 24), _game(1002, 2)]), \
             patch("main.time.sleep", side_effect=[None, InterruptedError]):
            with self.assertRaises(InterruptedError):
                main.auto_monitor_loop()
        mock_send.assert_not_called()
        mock_poll.assert_not_called()


def _game(gid, hours_from_now, team="БК Путилково", opp="Соперник"):
    dt = datetime.now(timezone.utc) + timedelta(hours=hours_from_now)
    return {"id": gid, "status": "open", "team": {"name": team}, "competitor_team": {"name": opp},
            "tournament": {"name": "Лига 1"}, "datetime": dt.strftime("%Y-%m-%dT%H:%M:%SZ")}

def _ok_resp(data):
    r = MagicMock(status_code=200, headers={})
    r.json.return_value = data
    return r


class TestReliability(unittest.TestCase):
    def setUp(self):
        import tempfile
        self.test_dir = tempfile.mkdtemp()
        self.orig_chats_file = main.CHATS_FILE
        main.CHATS_FILE = os.path.join(self.test_dir, "chats.json")
        reset_abl_cache()
        self.sleep = patch("main.time.sleep").start()

    def tearDown(self):
        import shutil
        patch.stopall()
        main.CHATS_FILE = self.orig_chats_file
        shutil.rmtree(self.test_dir, ignore_errors=True)

    # --- ABL API: повторы и кэш ---

    def test_abl_connection_failure_uses_one_retry_budget(self):
        from urllib3.exceptions import NewConnectionError

        with patch("main._HTTP_LOCAL", main.threading.local()), \
             patch("urllib3.connection.HTTPSConnection._new_conn",
                   side_effect=NewConnectionError(None, "сеть недоступна")) as connect:
            self.assertIsNone(main.fetch_raw_abl_games())
        self.assertEqual(connect.call_count, main.ABL_ATTEMPTS)

    @patch("main.http_get")
    def test_abl_retries_transient_errors(self, mock_get):
        import requests
        bad = MagicMock(status_code=502, headers={})
        bad.json.side_effect = ValueError("not json")
        mock_get.side_effect = [requests.exceptions.ConnectionError("reset"), bad, _ok_resp([_game(1, 10)])]
        games = main.fetch_raw_abl_games()
        self.assertEqual(len(games), 1)
        self.assertEqual(mock_get.call_count, 3)

    @patch("main.http_get")
    def test_abl_uses_stale_cache_for_commands_on_outage(self, mock_get):
        import requests
        main.ABL_GAMES_CACHE = [_game(1, 10)]
        main.ABL_GAMES_CACHE_TIME = main.time.time() - 600  # 10 мин — не свежий, но годный
        mock_get.side_effect = requests.exceptions.ConnectionError("down")
        game_id, _ = main.fetch_next_game("БК Путилково")
        self.assertEqual(game_id, 1)

    @patch("main.http_get")
    def test_abl_fresh_cache_skips_request(self, mock_get):
        main.ABL_GAMES_CACHE = [_game(1, 10)]
        main.ABL_GAMES_CACHE_TIME = main.time.time()
        self.assertEqual(len(main.fetch_raw_abl_games()), 1)
        mock_get.assert_not_called()

    @patch("main.http_get")
    def test_abl_fetches_next_page_when_it_may_contain_future_games(self, mock_get):
        p1 = _ok_resp([_game(1, 50)])
        p1.headers = {"X-Page-Next-Link": "http://x/?page=2"}
        p2 = _ok_resp([_game(2, -50)])
        p2.headers = {"X-Page-Next-Link": "http://x/?page=3"}
        mock_get.side_effect = [p1, p2]
        games = main.fetch_raw_abl_games()
        self.assertEqual([g["id"] for g in games], [1, 2])
        self.assertEqual(mock_get.call_count, 2)  # на 2-й странице только прошлое — дальше не идём

    # --- send_msg ---

    @patch("main.http_post")
    def test_send_msg_retries_network_error_and_is_bounded(self, mock_post):
        import requests
        mock_post.side_effect = requests.exceptions.ConnectionError("down")
        self.assertIsNone(main.send_msg("1", "x"))
        self.assertEqual(mock_post.call_count, main.SEND_ATTEMPTS)

    @patch("main.http_post")
    def test_send_msg_429_is_bounded(self, mock_post):
        r = MagicMock(status_code=429)
        r.json.return_value = {"ok": False, "parameters": {"retry_after": 1}}
        mock_post.return_value = r
        self.assertIsNone(main.send_msg("1", "x"))
        self.assertEqual(mock_post.call_count, main.SEND_ATTEMPTS)

    # --- Однократные уведомления о публикации расписания ---

    @patch("main.send_poll", return_value=43)
    @patch("main.send_msg", return_value=42)
    @patch("main.http_get")
    def test_watcher_reads_new_schedule_even_with_a_fresh_command_cache(self, get, send, poll):
        main.save_chats_config({"1": {"team": "БК Путилково"}})
        game = _game(50, 30)
        game["team"]["id"] = 8329
        other = _game(60, 35, team="BOOMS", opp="Метеор")
        main.ABL_GAMES_CACHE = [other]
        main.ABL_GAMES_CACHE_TIME = main.time.time()
        def respond(url, **kwargs):
            if "tournament_seasons/" in url:
                return _ok_resp([{"id": 231}])
            if "/teams/" in url:
                return _ok_resp([{"team": game["team"], "tournament_id": 4363}])
            self.assertIn("team_id=8329", url)
            self.assertIn("date_from=", url)
            self.assertIn("status=open", url)
            return _ok_resp([game])
        get.side_effect = respond
        self.assertTrue(main.monitor_tick())
        self.assertTrue(main.monitor_tick())
        send.assert_called_once()
        poll.assert_called_once()
        self.assertEqual(sum("/games/" in c.args[0] for c in get.call_args_list), 2)
        # Фильтр подписки не ограничивает выбор команды для разового запроса.
        msg = {"chat": {"id": 1, "type": "group"}}
        main.process_message({**msg, "text": "/game BOOMS"})
        self.assertIn("BOOMS — Метеор", send.call_args.args[1])
        main.process_message({**msg, "text": "/game Сатурн"})
        self.assertIn("Пока нет", send.call_args.args[1])
        self.assertEqual(main.load_chats_config()["1"]["team"], "БК Путилково")

    @patch("main.send_poll", return_value=43)
    @patch("main.send_msg", return_value=42)
    @patch("main.http_get")
    def test_several_subscriptions_share_one_fresh_league_check(self, get, send, poll):
        main.save_chats_config({"1": {"team": "Метеор"}, "2": {"team": "BOOMS"},
                                "3": {"team": "Спартак", "enabled": False}})
        get.side_effect = [_ok_resp([]), _ok_resp([_game(4, 3, "Метеор"), _game(5, 6, "BOOMS")])]
        with patch("main._season_catalog", return_value=(None, [])):
            self.assertTrue(main.monitor_tick())
            send.assert_not_called()
            self.assertTrue(main.monitor_tick())
        self.assertEqual(get.call_count, 2)
        self.assertNotIn("team_id=", get.call_args.args[0])
        self.assertIn("status=open", get.call_args.args[0])
        self.assertEqual([c.args[0] for c in poll.call_args_list], ["1", "2"])
        self.assertIn("Метеор", send.call_args_list[0].args[1])
        self.assertIn("BOOMS", send.call_args_list[1].args[1])

    @patch("main.send_poll", return_value=43)
    @patch("main.send_msg", return_value=42)
    @patch("main.http_get")
    def test_explicit_and_subscribed_names_do_not_mix_similar_teams(self, get, send, poll):
        main.save_chats_config({"1": {"team": "HDXSEVER"}, "2": {"team": "Метеор"}})
        men = _game(50, 20, "HDXСЕВЕР")
        women = _game(51, 10, "HDxSEVER WOMEN")
        men["team"]["id"], women["team"]["id"] = 18417, 14352
        get.return_value = _ok_resp([women])
        catalog = [{"team": men["team"]}, {"team": women["team"]}]
        with patch("main._season_catalog", return_value=({}, catalog)):
            main.monitor_tick()
            send.assert_not_called()
            self.assertIsNone(main.fetch_next_game("HDXSEVER")[0])
            self.assertEqual(main.fetch_next_game("HDxSEVER WOMEN")[0], 51)
            get.return_value = _ok_resp([women, men])
            main.monitor_tick()
        poll.assert_called_once()
        self.assertNotIn("WOMEN", send.call_args.args[1])

    def test_volume_write_failure_does_not_repeat_delivered_announcement(self):
        main.save_chats_config({"1": {"team": "Метеор"}})
        with patch("main.fetch_raw_abl_games", return_value=[_game(20, 2, "Метеор")]), \
             patch("main.send_msg", return_value=111) as send, patch("main.send_poll", return_value=222) as poll:
            with patch("main.os.replace", side_effect=OSError("disk full")):
                main.monitor_tick()
            main.monitor_tick()
            main.monitor_tick()
        send.assert_called_once()
        poll.assert_called_once()
        self.assertEqual(main.load_chats_config()["1"]["reminded_stages"], ["20:announced", "20:poll"])

    def test_monitor_runs_immediately_and_rechecks_in_ten_seconds(self):
        events = []
        def stop(delay):
            events.append(round(delay))
            raise InterruptedError
        with patch("main.monitor_tick", side_effect=lambda: events.append("check") or True), \
             patch("main.time.sleep", side_effect=stop), self.assertRaises(InterruptedError):
            main.auto_monitor_loop()
        self.assertEqual(events, ["check", 10])

    def _run_tick(self, games, send_ret=1):
        with patch("main.fetch_raw_abl_games", return_value=games), \
             patch("main.send_poll", return_value=2), \
             patch("main.send_msg", return_value=send_ret) as ms:
            ok = main.monitor_tick()
        return ok, ms

    def test_announced_game_stays_silent_as_start_approaches(self):
        main.save_chats_config({"1": {"team": "БК Путилково", "last_game_id": 5,
                                      "reminded_stages": ["5:announced", "5:poll"]}})
        game = _game(5, 48)
        start = main.parse_game_dt(game)
        with patch("main.fetch_raw_abl_games", return_value=[game]), \
             patch("main.send_poll") as poll, patch("main.send_msg") as send:
            for hours in (24, 10, 3, 1):
                with self.subTest(hours=hours):
                    self.assertTrue(main.monitor_tick(start - timedelta(hours=hours)))
        send.assert_not_called()
        poll.assert_not_called()

    def test_rescheduled_game_is_not_announced_again(self):
        main.save_chats_config({"1": {"team": "БК Путилково", "last_game_id": 5,
                                      "reminded_stages": ["5:announced", "5:poll"]}})
        _, ms = self._run_tick([_game(5, 24)])
        ms.assert_not_called()
        _, ms = self._run_tick([_game(5, 20)])
        ms.assert_not_called()

    def test_failed_send_is_retried_next_tick(self):
        main.save_chats_config({"1": {"team": "БК Путилково", "reminded_stages": []}})
        self._run_tick([_game(5, 24)], send_ret=None)
        _, ms = self._run_tick([_game(5, 24)])
        self.assertEqual(ms.call_count, 1)

    def test_tick_reports_failure_when_api_down(self):
        main.save_chats_config({"1": {"team": "Метеор"}})
        ok, ms = self._run_tick(None)
        self.assertFalse(ok)
        ms.assert_not_called()

    def test_monitor_does_not_resurrect_unset_chat(self):
        main.save_chats_config({"1": {"team": "БК Путилково", "reminded_stages": []}})
        def send_and_unset(chat_id, text):
            main.save_chats_config({})  # /unset пришёл, пока шла рассылка
            return 1
        with patch("main.fetch_raw_abl_games", return_value=[_game(5, 24)]), \
             patch("main.send_poll", return_value=2) as poll, \
             patch("main.send_msg", side_effect=send_and_unset):
            main.monitor_tick()
        self.assertEqual(main.load_chats_config(), {})
        poll.assert_not_called()

    def test_temporarily_missing_or_undated_game_is_not_announced_again(self):
        main.save_chats_config({"1": {"team": "БК Путилково", "last_game_id": 5,
                                      "reminded_stages": ["1:announced", "1:poll", "5:announced", "5:poll"]}})
        self._run_tick([_game(5, 100)])
        undated = _game(1, 110)
        undated["datetime"] = None
        self._run_tick([undated, _game(5, 100)])
        _, ms = self._run_tick([_game(1, 50), _game(5, 100)])
        ms.assert_not_called()

    def test_legacy_last_game_is_remembered_after_new_announcement(self):
        main.save_chats_config({"1": {"team": "БК Путилково", "last_game_id": 5}})
        games = [_game(6, 50), _game(5, 100)]
        _, first_send = self._run_tick(games)
        self.assertEqual(first_send.call_count, 1)
        self.assertIn("5:announced", main.load_chats_config()["1"]["reminded_stages"])
        _, next_send = self._run_tick(list(reversed(games)))
        next_send.assert_not_called()

    @patch("main.send_msg", return_value=1)
    def test_set_same_team_keeps_announcement_state(self, _):
        main.save_chats_config({"7": {"team": "БК Путилково", "division": "Старый дивизион", "last_game_id": 5,
                                      "reminded_stages": ["5:announced"], "announcement_message_ids": {"5": 99}}})
        main.process_message({"text": "/set БК Путилково", "chat": {"id": 7, "type": "private"}, "from": {"id": 1}})
        self.assertEqual(main.load_chats_config()["7"]["reminded_stages"], ["5:announced"])
        self.assertEqual(main.load_chats_config()["7"].get("announcement_message_ids"), {"5": 99})
        self.assertNotIn("division", main.load_chats_config()["7"])
        main.process_message({"text": "/set Другая", "chat": {"id": 7, "type": "private"}, "from": {"id": 1}})
        self.assertEqual(main.load_chats_config()["7"]["reminded_stages"], [])
        self.assertFalse(main.load_chats_config()["7"].get("announcement_message_ids"))

    def test_corrupt_config_without_backup_is_preserved(self):
        with open(main.CHATS_FILE, "w", encoding="utf-8") as f:
            f.write("{broken")
        self.assertEqual(main.load_chats_config(), {})
        self.assertTrue(any(n.startswith("chats.json.corrupt-") for n in os.listdir(self.test_dir)))

    def test_backoff_never_overflows(self):
        self.assertEqual(main._backoff(100000), main.MAX_BACKOFF_SEC)


class TestSupervisorWatchdog(unittest.TestCase):
    def test_stale_heartbeat_detected(self):
        import supervisor, tempfile
        d = tempfile.mkdtemp()
        files = [os.path.join(d, "a"), os.path.join(d, "b")]
        for f in files:
            open(f, "w").close()
        with patch.object(supervisor, "HEARTBEAT_FILES", files):
            start = main.time.time() - 10000
            self.assertIsNone(supervisor.heartbeat_stale(start))
            old = main.time.time() - 1000
            os.utime(files[0], (old, old))
            self.assertIn("a", supervisor.heartbeat_stale(start))
            # В период прогрева не убиваем
            self.assertIsNone(supervisor.heartbeat_stale(main.time.time()))

class TestPollFunctionality(unittest.TestCase):
    def setUp(self):
        import tempfile
        self.test_dir = tempfile.mkdtemp()
        self.orig_chats_file = main.CHATS_FILE
        main.CHATS_FILE = os.path.join(self.test_dir, "chats.json")
        self.sleep = patch("main.time.sleep").start()

    def tearDown(self):
        import shutil
        patch.stopall()
        main.CHATS_FILE = self.orig_chats_file
        shutil.rmtree(self.test_dir, ignore_errors=True)

    @patch("main.http_post")
    def test_send_poll_payload(self, mock_post):
        mock_resp = MagicMock(status_code=200)
        mock_resp.json.return_value = {"ok": True, "result": {"message_id": 991}}
        mock_post.return_value = mock_resp

        pid = main.send_poll("12345", "Игра vs ЦСКА: будешь?", ["Буду", "Не буду"], reply_to_message_id=55)
        self.assertEqual(pid, 991)
        mock_post.assert_called_once()
        call_json = mock_post.call_args[1]["json"]
        self.assertEqual(call_json["chat_id"], "12345")
        self.assertEqual(call_json["question"], "Игра vs ЦСКА: будешь?")
        self.assertEqual(call_json["options"], [{"text": "Буду"}, {"text": "Не буду"}])
        self.assertFalse(call_json["is_anonymous"])
        self.assertFalse(call_json["allows_multiple_answers"])
        self.assertEqual(call_json["reply_parameters"]["message_id"], 55)

    @patch("main.send_poll", return_value=888)
    @patch("main.send_msg", return_value=777)
    def test_announcement_creates_poll_under_post(self, mock_send, mock_poll):
        # При появлении нового расписания матча создаётся опрос под постом
        main.save_chats_config({"100": {"team": "БК Путилково", "enabled": True, "reminded_stages": []}})
        game = _game(42, 50, team="БК Путилково", opp="Спартак")

        with patch("main.fetch_raw_abl_games", return_value=[game]):
            ok = main.monitor_tick()

        self.assertTrue(ok)
        mock_send.assert_called_once()
        self.assertIn("Новое расписание матча", mock_send.call_args[0][1])

        mock_poll.assert_called_once()
        poll_chat_id, poll_q = mock_poll.call_args[0][0], mock_poll.call_args[0][1]
        self.assertEqual(poll_chat_id, "100")
        self.assertIn("vs Спартак", poll_q)
        self.assertIn("будешь", poll_q)
        self.assertEqual(mock_poll.call_args[1]["reply_to_message_id"], 777)

        cfg = main.load_chats_config()
        stages = cfg["100"]["reminded_stages"]
        self.assertIn("42:announced", stages)
        self.assertIn("42:poll", stages)

        with patch("main.fetch_raw_abl_games", return_value=[game]):
            main.monitor_tick()
        self.assertEqual(mock_send.call_count, 1)
        self.assertEqual(mock_poll.call_count, 1)

    def test_all_new_games_are_announced_with_polls_on_first_tick(self):
        main.save_chats_config({"100": {"team": "БК Путилково", "reminded_stages": []}})
        games = [_game(42, 50, opp="Спартак"), _game(43, 100, opp="Метеор"),
                 _game(44, 2, opp="ЦСКА")]
        with patch("main.fetch_raw_abl_games", return_value=games), \
             patch("main.send_msg", side_effect=[301, 302, 303]) as send, \
             patch("main.send_poll", return_value=401) as poll:
            main.monitor_tick()
            self.assertEqual(send.call_count, 3)
            self.assertTrue(all("Новое расписание матча" in call.args[1] for call in send.call_args_list))
            self.assertEqual([call.kwargs["reply_to_message_id"] for call in poll.call_args_list],
                             [301, 302, 303])
            self.assertIn("ЦСКА", poll.call_args_list[0].args[1])
            self.assertIn("Спартак", poll.call_args_list[1].args[1])
            self.assertIn("Метеор", poll.call_args_list[2].args[1])
            main.monitor_tick()
            self.assertEqual(send.call_count, 3)
            self.assertEqual(poll.call_count, 3)

    def test_failed_poll_is_retried_using_persisted_announcement_id(self):
        main.save_chats_config({"100": {"team": "БК Путилково", "reminded_stages": []}})
        games = [_game(42, 50)]
        with patch("main.fetch_raw_abl_games", return_value=games), \
             patch("main.send_msg", return_value=777) as send, \
             patch("main.send_poll", return_value=None):
            main.monitor_tick()
        send.assert_called_once()
        saved = main.load_chats_config()
        self.assertEqual(saved["100"].get("announcement_message_ids"), {"42": 777})
        self.assertNotIn("42:poll", saved["100"]["reminded_stages"])

        # Новый запуск получает только состояние с диска, включая id исходного поста.
        with patch("main.fetch_raw_abl_games", return_value=games), \
             patch("main.send_msg") as send_after_restart, \
             patch("main.send_poll", return_value=888) as poll_after_restart:
            main.monitor_tick()
            main.monitor_tick()
        send_after_restart.assert_not_called()
        poll_after_restart.assert_called_once()
        self.assertEqual(poll_after_restart.call_args.kwargs["reply_to_message_id"], 777)
        self.assertIn("42:poll", main.load_chats_config()["100"]["reminded_stages"])

    def test_legacy_announcement_can_get_missing_poll_without_new_post(self):
        main.save_chats_config({"100": {"team": "БК Путилково",
                                        "reminded_stages": ["42:announced"]}})
        with patch("main.fetch_raw_abl_games", return_value=[_game(42, 50)]), \
             patch("main.send_msg") as send, patch("main.send_poll", return_value=888) as poll:
            main.monitor_tick()
            main.monitor_tick()
        send.assert_not_called()
        poll.assert_called_once()
        self.assertIsNone(poll.call_args.kwargs.get("reply_to_message_id"))

    @patch("main.send_poll", return_value=999)
    @patch("main.fetch_raw_abl_games")
    def test_poll_command_creates_poll(self, mock_fetch, mock_poll):
        game = _game(10, 20, team="БК Путилково", opp="Метеор")
        mock_fetch.return_value = [game]

        main.save_chats_config({"200": {"team": "БК Путилково", "enabled": True}})
        msg = {
            "text": "/poll",
            "chat": {"id": 200, "type": "private"},
            "from": {"id": 1},
            "message_id": 50
        }
        main.process_message(msg)
        mock_poll.assert_called_once()
        self.assertIn("vs Метеор", mock_poll.call_args[0][1])

    @patch("main.send_msg", return_value=555)
    @patch("main.delete_later")
    @patch("main.is_group_admin", return_value=False)
    def test_poll_command_non_admin_rejected_in_group(self, mock_admin, mock_delete, mock_send):
        main.save_chats_config({"-100555": {"team": "БК Путилково", "enabled": True}})
        msg = {
            "text": "/poll",
            "chat": {"id": -100555, "type": "group"},
            "from": {"id": 99},
            "message_id": 70
        }
        main.process_message(msg)
        mock_send.assert_called_once()
        self.assertIn("Только администратор", mock_send.call_args[0][1])
        mock_delete.assert_called_once_with("-100555", [555, 70], delay=1.5)


if __name__ == "__main__":
    unittest.main()
