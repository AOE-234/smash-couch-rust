# Try a controller

[Back to Smash Couch](../README.md) · [Instructions for the original Mac app](https://github.com/AOE-234/metal-backend/blob/main/smash-couch/CONTROLLERS.md)

In the Rust preview, open **Try controllers**. You can do this without choosing files. All controller options are in the same app.

**If you’ve used the controller with this Mac before**, turn it on. Bring the Smash Couch window to the front and press a letter or symbol button once. Let go. If you see a player card, [try the buttons](#try-the-buttons).

## Connect for the first time

The easiest starting point is **Pairing help** in the top right of the controller screen. Choose the name of your controller. The last button on that page opens the right place for it.

### Xbox, PlayStation or original Switch

Choose **Open Bluetooth**. You can also open **System Settings → Bluetooth** on your Mac. Follow the row below and click **Connect** beside the controller’s name. Return to Smash Couch.

| What you have | What to press | How to join |
| --- | --- | --- |
| Xbox with Bluetooth | Turn it on. Hold the small pairing button on top until the Xbox light flashes quickly. | Press A. |
| PS4 DualShock 4 | Unplug the cable. Hold PS and Share until the light flashes. | Press ✕. |
| PS5 DualSense or Edge | Unplug the cable. Hold PS and Create until the light flashes. | Press ✕. |
| PlayStation Access | Unplug the cable. Hold PS and Profile until the light flashes. | Try a front button assigned in your profile. |
| Original Switch Pro | Hold the small sync button near the charging port until the lights move. | Press A. |
| Original Joy-Con | Hold the small round button on the inside edge. Connect each half separately. | For a pair, turn both on before joining. Press A on the right half. For one half, try the right one sideways. |

The original left Joy-Con alone has an incomplete layout. Connect the right half as well if you can.

Apple also has pairing instructions for [Xbox](https://support.apple.com/en-us/111101), [PlayStation](https://support.apple.com/en-us/111100) and [other compatible controllers](https://support.apple.com/en-us/111099).

### Switch 2

Choose **Find Switch 2** in Smash Couch. Allow Bluetooth if asked. Hold the small sync button on each controller until its lights move. The app searches for about a minute. You can choose **Stop search** and keep already connected controllers.

- **Two Joy-Con 2 for one person** — While both are waiting, hold L on the left half and R on the right together. Look for one player card.
- **One Joy-Con 2 per person** — Hold each half sideways. Tap an arrow on the left half or A on the right half.
- **Switch 2 Pro or wireless GameCube for Switch 2** — Press A. The GameCube option is for the wireless Switch 2 model.

If the Mac previously refused access, check **System Settings → Privacy & Security → Bluetooth** for Smash Couch. Open the app again and choose **Find Switch 2**.

### USB and other models

Some controllers work as soon as you plug them in. Try a cable that carries data. A charging-only cable may power the controller without connecting it. Other wireless models need to appear as a game controller on the Mac. Their button names can differ from the names on screen.

## Try the buttons

1. Choose **Test** on your card. If your controller is connected but hasn’t joined, look for **Test buttons** near the top.
2. Let go of the buttons and sticks. Press one button at a time. A dot means it’s pressed now. A check mark stays after you release it. Try moving each stick in all four directions.
3. Try the Start and Leave buttons here too. They won’t start a game or remove your card on this screen. It’s fine if your controller has fewer buttons.
4. Choose **Clear marks** to start over or **Done** to go back. On a player card, choose **Edit** for a name or **Leave** to free the seat.

There’s room for eight people. If someone disconnects, try turning their controller on again. Use **Free this place** on an empty reserved card if a different person needs it.

## If nothing happens

- **The controller appears in Bluetooth but there’s no card.** Click the Smash Couch window, release every button and try one front button again. Check that another device hasn’t taken the connection.
- **The wrong controller responds.** Start with one at a time. For Joy-Con 2, look for **Find by vibration** on the test screen.
- **You want to check the player without pairing anything.** Choose **Home → Check player**. That sample is silent and uses pretend controllers.
- **You want to play a game.** Use the [original Mac preview](https://github.com/AOE-234/metal-backend#readme). A successful button check in the Rust preview only shows what the app receives.

The Rust controller layouts have been checked with simulated input. Physical models, individual buttons and Bluetooth behavior still need hands-on checks.
