import assert from 'node:assert/strict'
import { readFile } from 'node:fs/promises'

// With KIRRA_PARKED_TRACE_CSV set, replay the original capture and compare the
// UI against the separately recorded ROS review. Otherwise test that review
// and use an explicitly synthetic CSV for importer regressions.
export async function checkStopTimeline(browser, base) {
  const page = await browser.newPage()
  const panel = page.locator('section').filter({ has: page.getByRole('heading', { name: 'Why did it stop?' }) })
  const visible = async text => panel.getByText(text, { exact: false }).first().waitFor()
  const input = panel.getByLabel('Open a Jetson trace CSV')
  async function upload(name, buffer) {
    await input.setInputFiles({ name, mimeType: 'text/csv', buffer })
  }
  async function checkParked() {
    await visible('+126.5 ms')
    await visible('TAJ_SUPERSEDED')
    await visible('+9.922 s')
    await visible('UNHEALTHY (105.0 ms after scan return)')
    for (const sample of ['99/99 samples zero', '99/99 samples empty', '199/199 samples zero']) await visible(sample)
    assert.match(await panel.innerText(), /Physical stopping time\s*·\s*Unmeasured/)
    assert.match(await panel.innerText(), /Motor-controller receipt\s*·\s*Unmeasured/)
  }

  try {
    await page.goto(base + '/live')
    await visible('Saved trace review')
    await checkParked()
    if (process.env.KIRRA_PARKED_TRACE_CSV) {
      await upload('trace-through-recovery.csv', await readFile(process.env.KIRRA_PARKED_TRACE_CSV))
      await visible('trace-through-recovery.csv')
      // Long recordings can contain several gaps. Select the reviewed event.
      const select = panel.getByRole('combobox')
      if (await select.count()) await select.selectOption({ label:
        await select.locator('option').filter({ hasText: '9.922 s' }).innerText() })
      await checkParked()
    }

    const csv = 'arrival_mono_ns,header_ns,topic,value\r\n' + [
      '1000000000,10,/scan,scan',
      '1010000000,,/kirra/perception_health,UNHEALTHY',
      '1150000000,,/kirra/perception_health,TAJ_SUPERSEDED:discarded=1',
      '1200000000,,/kirra/perception_speed_cap,0',
      '1230000000,,/cmd_vel_raw,"proposal,nonempty"',
      '2000000000,20,/scan,scan',
      '2105000000,,/kirra/perception_health,OK',
      '3000000000,30,/scan,scan',
    ].join('\r\n')
    await upload('synthetic.csv', Buffer.from(csv))
    await visible('+150.0 ms')
    await visible('0/1 samples empty')
    await visible('Reported forward speed · Unmeasured')
    await panel.getByRole('combobox').selectOption('1')
    await visible('Inconclusive')
    await visible('First post-return frame verdict unobserved')
    assert.match(await panel.innerText(), /Physical stopping time\s*·\s*Unmeasured/)

    await upload('invalid.csv', Buffer.from('arrival_mono_ns,topic,value\n20,/scan,x\n10,/scan,y'))
    assert.match(await panel.getByRole('alert').innerText(), /went backwards/)
    assert.equal(await panel.getByText('+126.5 ms', { exact: true }).count(), 0)
    await panel.getByRole('button', { name: 'Show parked trial' }).click()
    await checkParked()
  } finally {
    await page.close()
  }
}
